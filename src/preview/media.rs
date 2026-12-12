use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageReader};
use serde::Deserialize;
use tokio::process::Command;

const MAX_DECODED_DIM: u32 = 1920;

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
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

pub async fn probe_video_metadata(path: &Path) -> Result<VideoMeta> {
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

    let parsed: FfprobeOutput =
        serde_json::from_slice(&output.stdout).context("failed to parse ffprobe JSON")?;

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
    let mut candidates = Vec::with_capacity(3);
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
    candidates.push(std::env::temp_dir().join("fex-thumbs"));

    let mut last_err = None;
    for dir in candidates {
        match fs::create_dir_all(&dir) {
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

fn thumbnail_cache_path(path: &Path) -> Result<PathBuf> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta =
        fs::metadata(&canon).with_context(|| format!("failed to stat video {}", path.display()))?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut hasher = DefaultHasher::new();
    canon.hash(&mut hasher);
    meta.len().hash(&mut hasher);
    mtime_nanos.hash(&mut hasher);
    let key = hasher.finish();

    let dir = ensure_thumbnail_cache_dir()?;
    Ok(dir.join(format!("{key:016x}.jpg")))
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
            "scale='min(960,iw)':-2",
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
    let cache_path = thumbnail_cache_path(path)?;
    if let Ok(meta) = fs::metadata(&cache_path)
        && meta.len() > 0
    {
        return Ok(cache_path);
    }

    let tmp_path = cache_path.with_extension(format!("part-{}.jpg", std::process::id()));
    let seek = match duration_secs {
        Some(d) if d > 2.0 => (d * 0.1).clamp(1.0, 10.0),
        _ => 0.0,
    };

    let first_try = run_ffmpeg_extract(path, seek, &tmp_path).await;
    if first_try.is_err() && seek > 0.0 {
        // Fallback to frame 0 for short or oddly indexed streams.
        run_ffmpeg_extract(path, 0.0, &tmp_path).await?;
    } else {
        first_try?;
    }

    fs::rename(&tmp_path, &cache_path).with_context(|| {
        format!(
            "failed to finalize cached thumbnail {}",
            cache_path.display()
        )
    })?;
    Ok(cache_path)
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

        let thumb = extract_video_thumbnail(&video_path, meta.duration_secs)
            .await
            .unwrap();
        assert!(thumb.exists());
        let (decoded, thumb_meta) = load_image(&thumb).unwrap();
        assert_eq!(decoded.width(), 160);
        assert_eq!(thumb_meta.height, 120);
    }

    #[test]
    fn formats_video_duration() {
        assert_eq!(format_duration(5.0), "00:05");
        assert_eq!(format_duration(134.2), "02:14");
        assert_eq!(format_duration(3933.0), "1:05:33");
    }
}
