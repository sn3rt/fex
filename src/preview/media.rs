use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use image::{DynamicImage, ImageReader};
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::mp4::{Mp4Codec, Mp4File};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use serde::Deserialize;
use tokio::process::Command;

const MAX_DECODED_DIM: u32 = 1920;
/// Longest side, in pixels, of a rendered PDF page.
const PDF_RENDER_DIM: f32 = 960.0;
/// The built-in renderer reads the whole document into memory.
const MAX_PDF_BYTES: u64 = 512 * 1024 * 1024;
const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub format: String,
}

#[derive(Debug, Clone, Default)]
pub struct VideoMeta {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<f64>,
    pub codec: Option<String>,
    pub fps: Option<String>,
    pub format_name: Option<String>,
}

impl VideoMeta {
    pub fn summary_badge(&self) -> String {
        let mut parts = Vec::new();
        if let (Some(w), Some(h)) = (self.width, self.height) {
            parts.push(format!("{w}x{h}"));
        }
        if let Some(dur) = self.duration_secs {
            parts.push(format_duration(dur));
        }
        if let Some(ref codec) = self.codec {
            parts.push(codec.clone());
        }
        if let Some(ref fps) = self.fps {
            parts.push(fps.clone());
        }
        if parts.is_empty() {
            "Video".to_string()
        } else {
            parts.join(" | ")
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AudioMeta {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub date: Option<String>,
    pub duration_secs: Option<f64>,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u64>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u32>,
    pub has_cover_art: bool,
}

impl AudioMeta {
    pub fn summary_badge(&self) -> String {
        let mut parts = Vec::new();
        if let Some(dur) = self.duration_secs {
            parts.push(format_duration(dur));
        }
        if let Some(ref codec) = self.codec {
            parts.push(codec.to_uppercase());
        }
        if let Some(kbps) = self.bitrate_kbps {
            parts.push(format!("{kbps} kbps"));
        }
        if let Some(hz) = self.sample_rate_hz {
            parts.push(format!("{:.1} kHz", hz as f64 / 1000.0));
        }
        if parts.is_empty() {
            "Audio".to_string()
        } else {
            parts.join(" | ")
        }
    }
}

pub fn load_image(path: &Path) -> Result<(DynamicImage, ImageMeta)> {
    let reader = ImageReader::open(path)
        .with_context(|| format!("failed to open image {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("failed to detect image format for {}", path.display()))?;

    let format = reader
        .format()
        .map(|f| format!("{f:?}").to_uppercase())
        .unwrap_or_else(|| "IMAGE".to_string());

    let decoded = reader
        .decode()
        .with_context(|| format!("failed to decode image {}", path.display()))?;

    let width = decoded.width();
    let height = decoded.height();

    let resized = if width > MAX_DECODED_DIM || height > MAX_DECODED_DIM {
        decoded.thumbnail(MAX_DECODED_DIM, MAX_DECODED_DIM)
    } else {
        decoded
    };

    Ok((
        resized,
        ImageMeta {
            width,
            height,
            format,
        },
    ))
}

#[derive(Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
    bit_rate: Option<String>,
    disposition: Option<FfprobeDisposition>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Deserialize)]
struct FfprobeDisposition {
    attached_pic: Option<i32>,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    format_name: Option<String>,
    bit_rate: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

async fn run_ffprobe(path: &Path) -> Result<FfprobeOutput> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to execute ffprobe")?;

    if !output.status.success() {
        bail!("ffprobe exited with status {}", output.status);
    }

    serde_json::from_slice(&output.stdout).context("failed to parse ffprobe JSON")
}

pub async fn probe_video_metadata(path: &Path) -> Result<VideoMeta> {
    let parsed = run_ffprobe(path).await?;

    let video_stream = parsed
        .streams
        .into_iter()
        .find(|s| s.codec_type.as_deref() == Some("video"));

    let duration_secs = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0);

    let format_name = parsed
        .format
        .and_then(|f| f.format_name)
        .map(|s| s.split(',').next().unwrap_or(&s).to_string());

    let (width, height, codec, fps) = match video_stream {
        Some(vs) => (
            vs.width,
            vs.height,
            vs.codec_name,
            vs.avg_frame_rate.as_deref().and_then(parse_fps),
        ),
        None => (None, None, None, None),
    };

    Ok(VideoMeta {
        width,
        height,
        duration_secs,
        codec,
        fps,
        format_name,
    })
}

/// Read audio tags, stream properties and cover art without external tools.
pub fn load_audio(path: &Path) -> Result<(AudioMeta, Option<DynamicImage>)> {
    let probe = Probe::open(path)
        .with_context(|| format!("failed to open audio {}", path.display()))?
        .guess_file_type()?;
    let file_type = probe.file_type();

    let (file, codec): (TaggedFile, Option<&str>) = if file_type == Some(FileType::Mp4) {
        // `TaggedFile` drops the codec, which is what tells AAC from ALAC.
        let mp4 = Mp4File::read_from(&mut fs::File::open(path)?, ParseOptions::new())?;
        let codec = match mp4.properties().codec() {
            Some(Mp4Codec::AAC) => Some("aac"),
            Some(Mp4Codec::ALAC) => Some("alac"),
            Some(Mp4Codec::MP3) => Some("mp3"),
            Some(Mp4Codec::FLAC) => Some("flac"),
            _ => None,
        };
        (mp4.into(), codec)
    } else {
        let codec = match file_type {
            Some(FileType::Aac) => Some("aac"),
            Some(FileType::Flac) => Some("flac"),
            Some(FileType::Mpeg) => Some("mp3"),
            Some(FileType::Opus) => Some("opus"),
            Some(FileType::Vorbis) => Some("vorbis"),
            Some(FileType::Speex) => Some("speex"),
            Some(FileType::Wav) => Some("wav"),
            _ => None,
        };
        (probe.read()?, codec)
    };

    // The format's main tag wins, then any others (such as ID3v1).
    let primary = file.primary_tag_type();
    let mut tags: Vec<_> = file.tags().iter().collect();
    tags.sort_by_key(|tag| tag.tag_type() != primary);

    let lookup = |keys: &[ItemKey]| -> Option<String> {
        keys.iter().find_map(|key| {
            tags.iter()
                .filter_map(|tag| tag.get_string(*key))
                .map(str::trim)
                .find(|value| !value.is_empty())
                .map(str::to_string)
        })
    };

    let pictures = || tags.iter().flat_map(|tag| tag.pictures());
    let picture = pictures()
        .find(|pic| pic.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures().next());
    let cover = picture
        .and_then(|pic| image::load_from_memory(pic.data()).ok())
        .map(|img| {
            if img.width() > MAX_DECODED_DIM || img.height() > MAX_DECODED_DIM {
                img.thumbnail(MAX_DECODED_DIM, MAX_DECODED_DIM)
            } else {
                img
            }
        });

    let props = file.properties();
    let meta = AudioMeta {
        title: lookup(&[ItemKey::TrackTitle]),
        artist: lookup(&[ItemKey::TrackArtist, ItemKey::AlbumArtist]),
        album: lookup(&[ItemKey::AlbumTitle]),
        date: lookup(&[ItemKey::RecordingDate, ItemKey::Year, ItemKey::ReleaseDate]),
        duration_secs: Some(props.duration().as_secs_f64()).filter(|d| *d > 0.0),
        codec: codec.map(str::to_string),
        bitrate_kbps: props
            .audio_bitrate()
            .or(props.overall_bitrate())
            .filter(|kbps| *kbps > 0)
            .map(u64::from),
        sample_rate_hz: props.sample_rate().filter(|hz| *hz > 0),
        channels: props.channels().filter(|ch| *ch > 0).map(u32::from),
        has_cover_art: picture.is_some(),
    };
    Ok((meta, cover))
}

/// `ffprobe` fallback for formats [`load_audio`] cannot read, such as WMA.
pub async fn probe_audio_metadata(path: &Path) -> Result<AudioMeta> {
    let parsed = run_ffprobe(path).await?;

    let has_cover_art = parsed.streams.iter().any(|s| {
        s.disposition.as_ref().and_then(|d| d.attached_pic) == Some(1)
            || (s.codec_type.as_deref() == Some("video")
                && matches!(
                    s.codec_name.as_deref(),
                    Some("mjpeg" | "png" | "bmp" | "webp")
                ))
    });

    let audio_stream = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));

    let format_tags = parsed
        .format
        .as_ref()
        .map(|f| &f.tags)
        .cloned()
        .unwrap_or_default();
    let stream_tags = audio_stream.map(|s| &s.tags);

    let lookup_tag = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some((_, v)) = format_tags
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                && !v.trim().is_empty()
            {
                return Some(v.trim().to_string());
            }
            if let Some(stags) = stream_tags
                && let Some((_, v)) = stags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))
                && !v.trim().is_empty()
            {
                return Some(v.trim().to_string());
            }
        }
        None
    };

    let duration_secs = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0);

    let bitrate_kbps = audio_stream
        .and_then(|s| s.bit_rate.as_deref())
        .or_else(|| parsed.format.as_ref().and_then(|f| f.bit_rate.as_deref()))
        .and_then(|b| b.parse::<u64>().ok())
        .map(|bps| bps / 1000)
        .filter(|kbps| *kbps > 0);

    let sample_rate_hz = audio_stream
        .and_then(|s| s.sample_rate.as_deref())
        .and_then(|r| r.parse::<u32>().ok());

    Ok(AudioMeta {
        title: lookup_tag(&["title"]),
        artist: lookup_tag(&["artist", "album_artist"]),
        album: lookup_tag(&["album"]),
        date: lookup_tag(&["date", "year"]),
        duration_secs,
        codec: audio_stream.and_then(|s| s.codec_name.clone()),
        bitrate_kbps,
        sample_rate_hz,
        channels: audio_stream.and_then(|s| s.channels),
        has_cover_art,
    })
}

fn parse_fps(raw: &str) -> Option<String> {
    let (num, den) = raw.split_once('/')?;
    let n: f64 = num.parse().ok()?;
    let d: f64 = den.parse().ok()?;
    if d <= 0.0 || n <= 0.0 {
        return None;
    }
    let fps = n / d;
    if (fps - fps.round()).abs() < 0.05 {
        Some(format!("{:.0} fps", fps.round()))
    } else {
        Some(format!("{fps:.1} fps"))
    }
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.round() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let rem = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins:02}:{rem:02}")
    }
}

fn ensure_thumbnail_cache_dir() -> Result<PathBuf> {
    let mut candidates = Vec::with_capacity(2);
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        candidates.push(PathBuf::from(xdg).join("fex").join("thumbs"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        candidates.push(
            PathBuf::from(home)
                .join(".cache")
                .join("fex")
                .join("thumbs"),
        );
    }

    let mut last_err = None;
    for dir in candidates {
        match fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
        {
            Ok(()) => return Ok(dir),
            Err(err) => last_err = Some((dir, err)),
        }
    }

    match last_err {
        Some((dir, err)) => {
            Err(err).with_context(|| format!("failed to create cache dir {}", dir.display()))
        }
        None => bail!("no thumbnail cache directory available"),
    }
}

fn cache_key_for_file(path: &Path, salt: &str) -> Result<String> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta =
        fs::metadata(&canon).with_context(|| format!("failed to stat {}", path.display()))?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut hasher = DefaultHasher::new();
    salt.hash(&mut hasher);
    canon.hash(&mut hasher);
    meta.len().hash(&mut hasher);
    mtime_nanos.hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn thumbnail_cache_path(dir: &Path, path: &Path, salt: &str, ext: &str) -> Result<PathBuf> {
    let key = cache_key_for_file(path, salt)?;
    Ok(dir.join(format!("{key}.{ext}")))
}

async fn run_ffmpeg_extract(video_path: &Path, seek_secs: f64, out_path: &Path) -> Result<()> {
    let seek_arg = format!("{seek_secs:.2}");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-ss", &seek_arg, "-i"])
        .arg(video_path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(1280,iw)':-2",
            "-q:v",
            "3",
        ])
        .arg(out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .context("failed to execute ffmpeg")?;

    if !status.success() {
        bail!("ffmpeg exited with status {status}");
    }
    let meta = fs::metadata(out_path)?;
    if meta.len() == 0 {
        bail!("ffmpeg produced empty thumbnail");
    }
    Ok(())
}

pub async fn extract_video_thumbnail(path: &Path, duration_secs: Option<f64>) -> Result<PathBuf> {
    extract_video_thumbnail_in(path, duration_secs, &ensure_thumbnail_cache_dir()?).await
}

async fn extract_video_thumbnail_in(
    path: &Path,
    duration_secs: Option<f64>,
    cache_dir: &Path,
) -> Result<PathBuf> {
    let cache_path = thumbnail_cache_path(cache_dir, path, "video-v2", "jpg")?;
    if let Ok(meta) = fs::metadata(&cache_path)
        && meta.len() > 0
    {
        return Ok(cache_path);
    }

    let stage = crate::ops::private_tempdir_in(cache_dir)?;
    let tmp_path = stage.path().join("thumb.jpg");
    let seek = match duration_secs {
        Some(d) if d > 2.0 => (d * 0.1).clamp(1.0, 10.0),
        _ => 0.0,
    };

    let first_try = run_ffmpeg_extract(path, seek, &tmp_path).await;
    if first_try.is_err() && seek > 0.0 {
        run_ffmpeg_extract(path, 0.0, &tmp_path).await?;
    } else {
        first_try?;
    }

    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_path, &cache_path).with_context(|| {
        format!(
            "failed to finalize cached thumbnail {}",
            cache_path.display()
        )
    })?;
    Ok(cache_path)
}

pub async fn extract_audio_cover(path: &Path) -> Result<PathBuf> {
    let cache_dir = ensure_thumbnail_cache_dir()?;
    let cache_path = thumbnail_cache_path(&cache_dir, path, "audio-cover", "jpg")?;
    if let Ok(meta) = fs::metadata(&cache_path)
        && meta.len() > 0
    {
        return Ok(cache_path);
    }

    let stage = crate::ops::private_tempdir_in(&cache_dir)?;
    let tmp_path = stage.path().join("thumb.jpg");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(path)
        .args(["-an", "-map", "0:v:0", "-frames:v", "1", "-q:v", "3"])
        .arg(&tmp_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .context("failed to execute ffmpeg")?;

    if !status.success() {
        let _ = fs::remove_file(&tmp_path);
        bail!("ffmpeg cover extraction exited with {status}");
    }
    let meta = fs::metadata(&tmp_path)?;
    if meta.len() == 0 {
        let _ = fs::remove_file(&tmp_path);
        bail!("ffmpeg produced empty cover art");
    }

    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_path, &cache_path)?;
    Ok(cache_path)
}

pub async fn probe_pdf_pages(path: &Path) -> Option<u32> {
    let output = Command::new("pdfinfo")
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Pages:")
            && let Ok(n) = rest.trim().parse::<u32>()
        {
            return Some(n);
        }
    }
    None
}

pub struct PdfPreview {
    pub image_path: PathBuf,
    pub page_count: Option<u32>,
}

/// Render page 1 to `out_path` as PNG and return the document's page count.
///
/// Runs inside the hidden `fex --render-pdf` child process, see
/// [`render_pdf_page_image`].
pub fn render_pdf_to_png(path: &Path, out_path: &Path) -> Result<usize> {
    let size = fs::metadata(path)?.len();
    if size > MAX_PDF_BYTES {
        bail!("file is too large to render");
    }
    let pdf = Pdf::new(fs::read(path)?).map_err(|err| anyhow::anyhow!("{err}"))?;
    let pages = pdf.pages();
    let page = pages.first().context("PDF has no pages")?;

    let (width, height) = page.render_dimensions();
    let scale = PDF_RENDER_DIM / width.max(height);
    if !scale.is_finite() || width * scale < 1.0 || height * scale < 1.0 {
        bail!("unsupported page size {width}x{height}");
    }

    let pixmap = hayro::render(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let png = pixmap.into_png().context("failed to encode PDF page")?;
    fs::write(out_path, png)?;
    Ok(pages.len())
}

/// Render page 1 with the built-in renderer, or `pdftoppm` when that fails.
///
/// The built-in renderer runs in a child `fex`. A malformed PDF that panics,
/// overflows the stack or hangs then cannot take the UI down, and dropping this
/// future on cursor movement kills the render.
pub async fn render_pdf_page_image(path: &Path) -> Result<PdfPreview> {
    let cache_dir = ensure_thumbnail_cache_dir()?;
    let cache_path = thumbnail_cache_path(&cache_dir, path, "pdf-p1-v2", "png")?;
    let count_path = cache_path.with_extension("pages");
    if let Ok(meta) = fs::metadata(&cache_path)
        && meta.len() > 0
    {
        return Ok(PdfPreview {
            image_path: cache_path,
            page_count: fs::read_to_string(&count_path)
                .ok()
                .and_then(|n| n.trim().parse().ok()),
        });
    }

    let stage = crate::ops::private_tempdir_in(&cache_dir)?;
    let tmp_png = stage.path().join("page.png");
    let page_count = match run_builtin_pdf_render(path, &tmp_png).await {
        Ok(count) => Some(count),
        Err(err) => {
            if !crate::config::executable_on_path("pdftoppm") {
                return Err(err);
            }
            run_pdftoppm(path, &tmp_png).await?;
            probe_pdf_pages(path).await
        }
    };

    if let Some(count) = page_count {
        let tmp_count = stage.path().join("page.pages");
        fs::write(&tmp_count, count.to_string())?;
        fs::set_permissions(&tmp_count, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp_count, &count_path)?;
    }
    fs::set_permissions(&tmp_png, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_png, &cache_path)?;
    Ok(PdfPreview {
        image_path: cache_path,
        page_count,
    })
}

async fn run_builtin_pdf_render(path: &Path, out_path: &Path) -> Result<u32> {
    // Still works after the running binary was replaced by an upgrade.
    let exe = if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe()?
    };
    let child = Command::new(exe)
        .arg("--render-pdf")
        .arg(path)
        .arg(out_path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(PDF_RENDER_TIMEOUT, child)
        .await
        .context("PDF took too long to render")?
        .context("failed to start the PDF renderer")?;

    match output.status.code() {
        Some(0) => String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .context("PDF renderer returned no page count"),
        Some(1) => bail!("{}", String::from_utf8_lossy(&output.stderr).trim()),
        _ => bail!("PDF renderer crashed"),
    }
}

async fn run_pdftoppm(path: &Path, out_png: &Path) -> Result<()> {
    let status = Command::new("pdftoppm")
        .args([
            "-png",
            "-f",
            "1",
            "-l",
            "1",
            "-scale-to",
            "960",
            "-singlefile",
        ])
        .arg(path)
        .arg(out_png.with_extension(""))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .context("failed to execute pdftoppm")?;

    if !status.success() {
        bail!("pdftoppm exited with status {status}");
    }
    if fs::metadata(out_png)?.len() == 0 {
        bail!("pdftoppm produced empty PNG");
    }
    Ok(())
}

pub async fn extract_pdf_text(path: &Path) -> Result<String> {
    let output = Command::new("pdftotext")
        .args(["-f", "1", "-l", "1"])
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("failed to execute pdftotext")?;

    if !output.status.success() {
        bail!("pdftotext exited with status {}", output.status);
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let capped: String = text.lines().take(120).collect::<Vec<_>>().join("\n");
    Ok(capped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use tempfile::TempDir;

    #[test]
    fn loads_generated_png_image() {
        let dir = TempDir::new().unwrap();
        let img_path = dir.path().join("test.png");
        let img = RgbImage::from_pixel(64, 48, Rgb([120, 200, 255]));
        img.save(&img_path).unwrap();

        let (decoded, meta) = load_image(&img_path).unwrap();
        assert_eq!(meta.width, 64);
        assert_eq!(meta.height, 48);
        assert_eq!(meta.format, "PNG");
        assert_eq!(decoded.width(), 64);
    }

    #[tokio::test]
    async fn probes_and_extracts_synthetic_video_thumbnail() {
        if !crate::config::executable_on_path("ffmpeg")
            || !crate::config::executable_on_path("ffprobe")
        {
            return;
        }
        let dir = TempDir::new().unwrap();
        let video_path = dir.path().join("tiny.mp4");

        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=160x120:rate=10",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video_path)
            .status()
            .await
            .expect("ffmpeg must be available in devShell");
        assert!(status.success());

        let meta = probe_video_metadata(&video_path).await.unwrap();
        assert_eq!(meta.width, Some(160));
        assert_eq!(meta.height, Some(120));
        assert!(meta.duration_secs.unwrap_or(0.0) >= 0.8);

        let cache = crate::ops::private_tempdir_in(dir.path()).unwrap();
        let thumb = extract_video_thumbnail_in(&video_path, meta.duration_secs, cache.path())
            .await
            .unwrap();
        assert_eq!(thumb.parent(), Some(cache.path()));
        assert!(thumb.exists());
        assert_eq!(
            fs::metadata(&thumb).unwrap().permissions().mode() & 0o077,
            0
        );
        let (decoded, thumb_meta) = load_image(&thumb).unwrap();
        assert_eq!(decoded.width(), 160);
        assert_eq!(thumb_meta.height, 120);
    }

    #[tokio::test]
    async fn probes_synthetic_tagged_audio() {
        if !crate::config::executable_on_path("ffmpeg")
            || !crate::config::executable_on_path("ffprobe")
        {
            return;
        }
        let dir = TempDir::new().unwrap();
        let audio_path = dir.path().join("tone.ogg");

        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-metadata",
                "title=Test Tone",
                "-metadata",
                "artist=fex",
            ])
            .arg(&audio_path)
            .status()
            .await
            .expect("ffmpeg must be available in devShell");
        assert!(status.success());

        let meta = probe_audio_metadata(&audio_path).await.unwrap();
        assert_eq!(meta.title.as_deref(), Some("Test Tone"));
        assert_eq!(meta.artist.as_deref(), Some("fex"));
        assert!(meta.duration_secs.unwrap_or(0.0) >= 0.8);
    }

    #[test]
    fn loads_audio_tags_and_cover_without_external_tools() {
        use lofty::config::WriteOptions;
        use lofty::picture::{MimeType, Picture};
        use lofty::tag::{Tag, TagExt, TagType};

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tone.wav");
        // One second of 8 kHz mono 16-bit silence.
        let data_len = 16_000u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8_000u32.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(wav.len() + data_len as usize, 0);
        fs::write(&path, wav).unwrap();

        let mut png = std::io::Cursor::new(Vec::new());
        RgbImage::from_pixel(8, 6, Rgb([1, 2, 3]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.insert_text(ItemKey::TrackTitle, "Test Tone".to_string());
        tag.insert_text(ItemKey::TrackArtist, "fex".to_string());
        tag.push_picture(
            Picture::unchecked(png.into_inner())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Png)
                .build(),
        );
        tag.save_to_path(&path, WriteOptions::default()).unwrap();

        let (meta, cover) = load_audio(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Test Tone"));
        assert_eq!(meta.artist.as_deref(), Some("fex"));
        assert_eq!(meta.duration_secs, Some(1.0));
        assert_eq!(meta.sample_rate_hz, Some(8_000));
        assert_eq!(meta.channels, Some(1));
        assert!(meta.has_cover_art);
        assert_eq!(cover.unwrap().width(), 8);
    }

    #[test]
    fn rejects_invalid_pdf_and_audio() {
        let dir = TempDir::new().unwrap();
        let pdf = dir.path().join("bad.pdf");
        let out = dir.path().join("page.png");
        fs::write(&pdf, b"not a pdf").unwrap();
        assert!(render_pdf_to_png(&pdf, &out).is_err());
        assert!(!out.exists());

        let audio = dir.path().join("bad.wma");
        fs::write(&audio, b"not audio").unwrap();
        assert!(load_audio(&audio).is_err());
    }

    #[test]
    fn renders_minimal_pdf_first_page() {
        let dir = TempDir::new().unwrap();
        let pdf_path = dir.path().join("hello.pdf");
        // Valid minimal single-page PDF document.
        let minimal_pdf = b"%PDF-1.4\n\
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
2 0 obj<</Type/Pages/Count 1/Kids[3 0 R]>>endobj\n\
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n\
4 0 obj<</Length 44>>stream\nBT /F1 18 Tf 20 50 Td (Hello fex) Tj ET\nendstream endobj\n\
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n\
xref\n0 6\n0000000000 65535 f \n0000000009 00000 n \n0000000054 00000 n \n0000000105 00000 n \n0000000219 00000 n \n0000000311 00000 n \n\
trailer<</Size 6/Root 1 0 R>>\nstartxref\n379\n%%EOF\n";
        fs::write(&pdf_path, minimal_pdf).unwrap();

        let png = dir.path().join("page.png");
        assert_eq!(render_pdf_to_png(&pdf_path, &png).unwrap(), 1);
        let (decoded, meta) = load_image(&png).unwrap();
        assert_eq!(meta.format, "PNG");
        assert_eq!((decoded.width(), decoded.height()), (960, 480));
        // The text uses a standard font that is not embedded in the PDF.
        assert!(decoded.to_luma8().pixels().any(|px| px.0[0] < 64));
    }

    #[test]
    fn formats_video_duration() {
        assert_eq!(format_duration(5.0), "00:05");
        assert_eq!(format_duration(134.2), "02:14");
        assert_eq!(format_duration(3933.0), "1:05:33");
    }
}
