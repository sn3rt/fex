use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use image::{DynamicImage, RgbImage};
use ratatui::layout::Size;
use ratatui_image::Resize;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{PreviewConfig, executable_on_path};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum VideoCommand {
    Start { generation: u64, path: PathBuf },
    Stop,
}

pub struct VideoFrame {
    pub generation: u64,
    pub protocol: Protocol,
}

pub fn pack_size(w: u16, h: u16) -> u32 {
    ((w as u32) << 16) | (h as u32)
}

pub fn unpack_size(packed: u32) -> Size {
    let w = ((packed >> 16) & 0xFFFF) as u16;
    let h = (packed & 0xFFFF) as u16;
    Size::new(w.max(16), h.max(8))
}

pub fn spawn_video_player(
    picker: Picker,
    preview_cfg: Arc<RwLock<PreviewConfig>>,
    render_size: Arc<AtomicU32>,
) -> (
    mpsc::UnboundedSender<VideoCommand>,
    mpsc::UnboundedReceiver<VideoFrame>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<VideoCommand>();
    let (frame_tx, frame_rx) = mpsc::unbounded_channel::<VideoFrame>();

    tokio::spawn(async move {
        let mut active_task: Option<JoinHandle<()>> = None;

        while let Some(cmd) = cmd_rx.recv().await {
            let mut latest = cmd;
            while let Ok(newer) = cmd_rx.try_recv() {
                latest = newer;
            }

            if let Some(handle) = active_task.take() {
                handle.abort();
            }

            match latest {
                VideoCommand::Stop => {}
                VideoCommand::Start { generation, path } => {
                    if !executable_on_path("ffmpeg") {
                        continue;
                    }
                    let picker_clone = picker.clone();
                    let cfg_clone = preview_cfg.read().map(|c| c.clone()).unwrap_or_default();
                    let size_clone = Arc::clone(&render_size);
                    let tx_clone = frame_tx.clone();

                    active_task = Some(tokio::spawn(async move {
                        if cfg_clone.debounce_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(cfg_clone.debounce_ms)).await;
                        }
                        let _ = stream_video_frames(
                            generation,
                            path,
                            picker_clone,
                            cfg_clone,
                            size_clone,
                            tx_clone,
                        )
                        .await;
                    }));
                }
            }
        }

        if let Some(handle) = active_task {
            handle.abort();
        }
    });

    (cmd_tx, frame_rx)
}

async fn stream_video_frames(
    generation: u64,
    path: PathBuf,
    picker: Picker,
    cfg: PreviewConfig,
    render_size: Arc<AtomicU32>,
    frame_tx: mpsc::UnboundedSender<VideoFrame>,
) -> Result<()> {
    let fps = cfg.video_fps.clamp(1, 30);
    let max_w = cfg.video_max_width.clamp(120, 960);
    let max_h = (max_w * 3 / 4).max(90);
    let vf = format!(
        "fps={fps},scale='min({max_w},iw)':'min({max_h},ih)':force_original_aspect_ratio=decrease"
    );

    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-re", "-stream_loop", "-1", "-i"])
        .arg(&path)
        .args([
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &vf,
            "-f",
            "image2pipe",
            "-vcodec",
            "ppm",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let Some(stdout) = child.stdout.take() else {
        bail!("failed to capture ffmpeg stdout");
    };

    let mut reader = BufReader::with_capacity(256 * 1024, stdout);

    while let Some((width, height, rgb_bytes)) = read_ppm_frame(&mut reader).await? {
        let Some(rgb) = RgbImage::from_raw(width, height, rgb_bytes) else {
            continue;
        };
        let dyn_img = DynamicImage::ImageRgb8(rgb);
        let size = unpack_size(render_size.load(Ordering::Relaxed));
        let picker_for_frame = picker.clone();

        let protocol_res = tokio::task::spawn_blocking(move || {
            picker_for_frame.new_protocol(dyn_img, size, Resize::Fit(None))
        })
        .await;

        if let Ok(Ok(protocol)) = protocol_res
            && frame_tx
                .send(VideoFrame {
                    generation,
                    protocol,
                })
                .is_err()
        {
            break;
        }
    }

    let _ = child.kill().await;
    Ok(())
}

/// Parses a single binary PPM (`P6`) frame from an async buffered stream.
/// Returns `Ok(None)` cleanly on EOF between frames.
pub async fn read_ppm_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<(u32, u32, Vec<u8>)>> {
    let Some(magic) = read_ppm_token(reader).await? else {
        return Ok(None);
    };
    if magic != "P6" {
        bail!("unexpected PPM header '{magic}'");
    }
    let Some(w_str) = read_ppm_token(reader).await? else {
        return Ok(None);
    };
    let Some(h_str) = read_ppm_token(reader).await? else {
        return Ok(None);
    };
    let Some(max_str) = read_ppm_token(reader).await? else {
        return Ok(None);
    };

    let width: u32 = w_str.parse()?;
    let height: u32 = h_str.parse()?;
    let maxval: u32 = max_str.parse()?;
    if width == 0 || height == 0 || maxval != 255 {
        bail!("unsupported PPM dimensions {width}x{height} maxval={maxval}");
    }

    let byte_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| anyhow::anyhow!("PPM frame dimensions overflow"))?;
    if byte_len > MAX_FRAME_BYTES {
        bail!("PPM frame exceeds maximum size ({byte_len} bytes)");
    }

    let mut data = vec![0u8; byte_len];
    reader.read_exact(&mut data).await?;
    Ok(Some((width, height, data)))
}

async fn read_ppm_token<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<Option<String>> {
    let mut byte = [0u8; 1];

    // Skip whitespace and `#` comment lines.
    let first = loop {
        match reader.read(&mut byte).await? {
            0 => return Ok(None),
            _ => {
                let b = byte[0];
                if b == b'#' {
                    loop {
                        if reader.read(&mut byte).await? == 0 || byte[0] == b'\n' {
                            break;
                        }
                    }
                } else if !b.is_ascii_whitespace() {
                    break b;
                }
            }
        }
    };

    let mut token = vec![first];
    loop {
        if reader.read(&mut byte).await? == 0 {
            break;
        }
        let b = byte[0];
        if b.is_ascii_whitespace() {
            // Note: for the `maxval` token, this consumes the single trailing whitespace
            // byte separating the header from raw RGB pixel bytes.
            break;
        }
        token.push(b);
        if token.len() > 32 {
            bail!("malformed PPM header token");
        }
    }

    Ok(Some(String::from_utf8(token)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::TempDir;

    #[tokio::test]
    async fn parses_back_to_back_ppm_frames() {
        let mut stream = Vec::new();
        // Frame 1: 2x1 red + green
        stream.extend_from_slice(b"P6\n# comment\n2 1\n255\n");
        stream.extend_from_slice(&[255, 0, 0, 0, 255, 0]);
        // Frame 2: 1x1 blue
        stream.extend_from_slice(b"P6 1 1 255\n");
        stream.extend_from_slice(&[0, 0, 255]);

        let mut reader = BufReader::new(Cursor::new(stream));

        let (w1, h1, d1) = read_ppm_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!((w1, h1), (2, 1));
        assert_eq!(d1, vec![255, 0, 0, 0, 255, 0]);

        let (w2, h2, d2) = read_ppm_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!((w2, h2), (1, 1));
        assert_eq!(d2, vec![0, 0, 255]);

        assert!(read_ppm_frame(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn streams_live_frames_from_synthetic_video() {
        if !executable_on_path("ffmpeg") {
            return;
        }
        let dir = TempDir::new().unwrap();
        let video_path = dir.path().join("clip.mp4");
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
            .unwrap();
        assert!(status.success());

        let render_size = Arc::new(AtomicU32::new(pack_size(40, 15)));
        let cfg = PreviewConfig {
            debounce_ms: 0,
            video_fps: 10,
            ..Default::default()
        };
        let (tx, mut rx) = spawn_video_player(
            Picker::halfblocks(),
            Arc::new(RwLock::new(cfg)),
            render_size,
        );
        tx.send(VideoCommand::Start {
            generation: 7,
            path: video_path,
        })
        .unwrap();

        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for first video frame")
            .expect("video player channel closed unexpectedly");
        assert_eq!(frame.generation, 7);

        let _ = tx.send(VideoCommand::Stop);
    }
}
