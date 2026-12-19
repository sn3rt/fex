use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::{DynamicImage, RgbImage, RgbaImage};
use ratatui::layout::Size;
use ratatui_image::Resize;
use ratatui_image::picker::{Capability, Picker, ProtocolType};
use ratatui_image::protocol::{Protocol, kitty::Kitty};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{PreviewConfig, executable_on_path};
use crate::remote::SshSession;

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Fixed 24-bit Kitty image ID reused in-place across every live video frame.
/// Reusing a single ID replaces the previous frame's texture atomically instead of
/// accumulating hundreds of leaked images until the terminal evicts textures.
pub const VIDEO_KITTY_ID: u32 = 0x007F_0001;

pub fn kitty_delete_video_seq(is_tmux: bool) -> String {
    if is_tmux {
        format!("\x1bPtmux;\x1b\x1b_Ga=d,d=i,i={VIDEO_KITTY_ID},q=2\x1b\x1b\\\x1b\\")
    } else {
        format!("\x1b_Ga=d,d=i,i={VIDEO_KITTY_ID},q=2\x1b\\")
    }
}

#[derive(Clone)]
pub enum VideoCommand {
    Start {
        generation: u64,
        path: PathBuf,
        remote: Option<Arc<SshSession>>,
    },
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
    mpsc::Receiver<VideoFrame>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<VideoCommand>();
    // Bounded to 1 frame in flight so the decoder paces cleanly and never leaks
    // untransmitted Kitty SHM frames when the UI is busy.
    let (frame_tx, frame_rx) = mpsc::channel::<VideoFrame>(1);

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
                VideoCommand::Start {
                    generation,
                    path,
                    remote,
                } => {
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
                            remote,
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
    remote: Option<Arc<SshSession>>,
    picker: Picker,
    cfg: PreviewConfig,
    render_size: Arc<AtomicU32>,
    frame_tx: mpsc::Sender<VideoFrame>,
) -> Result<()> {
    let fps = cfg.video_fps.clamp(1, 30);
    let max_dim = cfg.video_max_width.clamp(160, 1920);
    let font = picker.font_size();

    loop {
        let stream_size = unpack_size(render_size.load(Ordering::Relaxed));
        let (target_w, target_h) = compute_target_pixels(stream_size, font, max_dim);
        let vf = format!(
            "fps={fps},scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:flags=fast_bilinear"
        );

        let mut ssh_feeder: Option<tokio::process::Child> = None;
        let mut child = if let Some(ref session) = remote {
            let mut cat_child = session.spawn_cat_stream(&path)?;
            let cat_stdout = cat_child
                .stdout
                .take()
                .context("failed to capture ssh cat stdout")?;
            let std_in: Stdio = cat_stdout.try_into()?;
            ssh_feeder = Some(cat_child);
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-re",
                    "-i",
                    "pipe:0",
                    "-an",
                    "-sn",
                    "-dn",
                    "-vf",
                    &vf,
                    "-pix_fmt",
                    "rgb24",
                    "-f",
                    "image2pipe",
                    "-vcodec",
                    "ppm",
                    "-",
                ])
                .stdin(std_in)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?
        } else {
            Command::new("ffmpeg")
                .args(["-v", "error", "-re", "-stream_loop", "-1", "-i"])
                .arg(&path)
                .args([
                    "-an",
                    "-sn",
                    "-dn",
                    "-vf",
                    &vf,
                    "-pix_fmt",
                    "rgb24",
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
                .spawn()?
        };

        let Some(stdout) = child.stdout.take() else {
            bail!("failed to capture ffmpeg stdout");
        };

        let mut reader = BufReader::with_capacity(512 * 1024, stdout);
        let mut resized = false;

        while let Some((width, height, rgb_bytes)) = read_ppm_frame(&mut reader).await? {
            let current_size = unpack_size(render_size.load(Ordering::Relaxed));
            if current_size != stream_size {
                resized = true;
                break;
            }

            let picker_for_frame = picker.clone();
            let protocol_res = tokio::task::spawn_blocking(move || {
                encode_video_frame(&picker_for_frame, width, height, rgb_bytes, current_size)
            })
            .await;

            if let Ok(Ok(protocol)) = protocol_res
                && frame_tx
                    .send(VideoFrame {
                        generation,
                        protocol,
                    })
                    .await
                    .is_err()
            {
                let _ = child.kill().await;
                if let Some(mut feeder) = ssh_feeder {
                    let _ = feeder.kill().await;
                }
                return Ok(());
            }
        }

        let _ = child.kill().await;
        if let Some(mut feeder) = ssh_feeder {
            let _ = feeder.kill().await;
        }
        if !resized {
            break;
        }
    }

    Ok(())
}

fn compute_target_pixels(
    pane_size: Size,
    font: ratatui_image::FontSize,
    max_dim: u32,
) -> (u32, u32) {
    let raw_w = u32::from(pane_size.width).saturating_mul(u32::from(font.width).max(1));
    let raw_h = u32::from(pane_size.height).saturating_mul(u32::from(font.height).max(1));
    let w = raw_w.clamp(160, max_dim);
    let h = raw_h.clamp(120, max_dim);
    // Keep even dimensions so swscale/yuv conversion never hits odd-dimension quirks.
    ((w & !1).max(2), (h & !1).max(2))
}

fn encode_video_frame(
    picker: &Picker,
    width: u32,
    height: u32,
    rgb_bytes: Vec<u8>,
    pane_size: Size,
) -> Result<Protocol> {
    if picker.protocol_type() == ProtocolType::Kitty {
        let font = picker.font_size();
        let font_w = u32::from(font.width).max(1);
        let font_h = u32::from(font.height).max(1);

        let pane_px_w = u32::from(pane_size.width) * font_w;
        let pane_px_h = u32::from(pane_size.height) * font_h;
        let ratio = (pane_px_w as f64 / width as f64).min(pane_px_h as f64 / height as f64);
        let scaled_w = ((width as f64 * ratio).round() as u32).max(1);
        let scaled_h = ((height as f64 * ratio).round() as u32).max(1);
        let cell_w = scaled_w.div_ceil(font_w).clamp(1, pane_size.width as u32) as u16;
        let cell_h = scaled_h.div_ceil(font_h).clamp(1, pane_size.height as u32) as u16;
        let cell_size = Size::new(cell_w, cell_h);

        // Pad the raw RGB frame with transparent pixels to match the cell box's exact
        // aspect ratio so Kitty/forn scales it on the GPU with zero aspect distortion
        // and zero CPU image resampling.
        let box_w = u32::from(cell_w) * font_w;
        let box_h = u32::from(cell_h) * font_h;
        let (pad_w, pad_h) = aspect_padded_dims(width, height, box_w, box_h);
        let rgba = pack_rgb_into_padded_rgba(&rgb_bytes, width, height, pad_w, pad_h)?;
        let caps = picker.capabilities();
        let kitty = Kitty::new(
            DynamicImage::ImageRgba8(rgba),
            cell_size,
            VIDEO_KITTY_ID,
            picker.tmux_detected(),
            caps.contains(&Capability::KittyCompression),
            caps.contains(&Capability::KittySharedMemory),
        )?;
        return Ok(Protocol::Kitty(kitty));
    }

    let Some(rgb) = RgbImage::from_raw(width, height, rgb_bytes) else {
        bail!("invalid RGB frame buffer length");
    };
    let dyn_img = DynamicImage::ImageRgb8(rgb);
    Ok(picker.new_protocol(dyn_img, pane_size, Resize::Scale(None))?)
}

fn aspect_padded_dims(img_w: u32, img_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if box_w == 0 || box_h == 0 {
        return (img_w, img_h);
    }
    let lhs = u64::from(img_w) * u64::from(box_h);
    let rhs = u64::from(img_h) * u64::from(box_w);
    if lhs >= rhs {
        let pad_h = lhs.div_ceil(u64::from(box_w)).max(u64::from(img_h)) as u32;
        (img_w, pad_h)
    } else {
        let pad_w = rhs.div_ceil(u64::from(box_h)).max(u64::from(img_w)) as u32;
        (pad_w, img_h)
    }
}

fn pack_rgb_into_padded_rgba(
    rgb: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<RgbaImage> {
    let expected = (src_w as usize) * (src_h as usize) * 3;
    if rgb.len() != expected || dst_w < src_w || dst_h < src_h {
        bail!("invalid frame dimensions for RGBA packing");
    }
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let src_stride = (src_w as usize) * 3;
    let dst_stride = (dst_w as usize) * 4;
    for y in 0..(src_h as usize) {
        let src_row = &rgb[y * src_stride..(y + 1) * src_stride];
        let dst_row = &mut out[y * dst_stride..y * dst_stride + (src_w as usize) * 4];
        for (px_in, px_out) in src_row
            .as_chunks::<3>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            px_out[0] = px_in[0];
            px_out[1] = px_in[1];
            px_out[2] = px_in[2];
            px_out[3] = 255;
        }
    }
    RgbaImage::from_raw(dst_w, dst_h, out)
        .ok_or_else(|| anyhow::anyhow!("failed to construct padded RGBA frame"))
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
            remote: None,
        })
        .unwrap();

        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for first video frame")
            .expect("video player channel closed unexpectedly");
        assert_eq!(frame.generation, 7);

        let _ = tx.send(VideoCommand::Stop);
    }

    #[test]
    fn packs_rgb_into_aspect_padded_rgba_for_full_pane_kitty() {
        let (pw, ph) = aspect_padded_dims(1280, 720, 1800, 1020);
        assert_eq!(pw, 1280);
        assert_eq!(ph, 726);

        let rgb = vec![10, 20, 30, 40, 50, 60]; // 2x1
        let rgba = pack_rgb_into_padded_rgba(&rgb, 2, 1, 2, 2).unwrap();
        assert_eq!(rgba.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(rgba.get_pixel(1, 0).0, [40, 50, 60, 255]);
        assert_eq!(rgba.get_pixel(0, 1).0, [0, 0, 0, 0]);
        assert_eq!(rgba.get_pixel(1, 1).0, [0, 0, 0, 0]);
    }
}
