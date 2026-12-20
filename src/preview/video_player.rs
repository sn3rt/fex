use std::fmt::Write as _;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::{DynamicImage, RgbImage};
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Rect, Size};
use ratatui::style::Color;
use ratatui::widgets::Widget;
use ratatui_image::Resize;
use ratatui_image::picker::{Capability, Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{PreviewConfig, executable_on_path};
use crate::remote::SshSession;

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// When a terminal does not advertise Kitty POSIX shared memory (`t=s`), inline
/// Base64 frames travel over the PTY pipe. Capping the fallback dimension to 640px
/// and 15 fps (combined with 24-bit RGB instead of 32-bit RGBA) reduces PTY traffic
/// by ~5x so playback stays smooth even without shared memory.
const INLINE_FALLBACK_MAX_DIM: u32 = 640;
const INLINE_FALLBACK_MAX_FPS: u32 = 15;

/// Fixed 24-bit Kitty image ID reused in-place across every live video frame.
/// Reusing a single ID replaces the previous frame's texture atomically instead of
/// accumulating hundreds of leaked images until the terminal evicts textures.
pub const VIDEO_KITTY_ID: u32 = 0x007F_0001;

/// Unicode placeholder character reserved by the Kitty graphics protocol.
const KITTY_PLACEHOLDER: char = '\u{10EEEE}';
const UNIT_WIDTH: CellDiffOption = CellDiffOption::ForcedWidth(NonZeroU16::new(1).unwrap());

#[cfg(target_os = "linux")]
static SHM_FRAME_COUNTER: AtomicU64 = AtomicU64::new(1);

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

/// Decoded live video frame ready to render.
pub struct VideoFrame {
    pub generation: u64,
    pub content: VideoFrameContent,
}

/// Rendered representation of a live video frame.
pub enum VideoFrameContent {
    /// Direct Kitty graphics frame: the transmit escape sequence is written
    /// straight to stdout inside DEC Mode 2026 synchronized output (never copied
    /// into ratatui's cell buffer), while the widget only emits lightweight
    /// Unicode placeholder cells that diff to zero bytes on subsequent frames.
    KittyDirect(KittyVideoFrame),
    /// Non-Kitty fallback (Sixel, iTerm2, Halfblocks, or non-Linux Kitty SHM).
    Protocol(Protocol),
}

impl VideoFrameContent {
    pub fn take_transmit_seq(&mut self) -> Option<String> {
        match self {
            Self::KittyDirect(frame) => frame.take_transmit_seq(),
            Self::Protocol(_) => None,
        }
    }
}

pub struct KittyVideoFrame {
    pub cell_size: Size,
    transmit_seq: Option<String>,
    #[cfg(target_os = "linux")]
    shm_cleanup_path: Option<PathBuf>,
}

impl KittyVideoFrame {
    pub fn take_transmit_seq(&mut self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            // Once we actually write the `t=s` transmit sequence to stdout, the
            // terminal owns and unlinks the shared-memory object.
            self.shm_cleanup_path = None;
        }
        self.transmit_seq.take()
    }
}

impl Drop for KittyVideoFrame {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(path) = self.shm_cleanup_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Lightweight ratatui widget that draws only the Kitty Unicode placeholder grid
/// for `VIDEO_KITTY_ID`. Because cell symbols remain identical from frame to frame,
/// ratatui's buffer diff emits zero cell redraws while the video plays.
pub struct KittyVideoWidget {
    cell_size: Size,
}

impl KittyVideoWidget {
    pub fn new(cell_size: Size) -> Self {
        Self { cell_size }
    }
}

impl Widget for KittyVideoWidget {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let [id_extra, id_r, id_g, id_b] = VIDEO_KITTY_ID.to_be_bytes();
        let fg = Color::Rgb(id_r, id_g, id_b);
        let id_extra = u16::from(id_extra);

        let max = KITTY_DIACRITICS.len() as u16;
        let width = area.width.min(self.cell_size.width).min(max);
        let height = area.height.min(self.cell_size.height).min(max);

        let mut symbol = String::with_capacity(16);
        for y in 0..height {
            for x in 0..width {
                let Some(cell) = buf.cell_mut((area.left() + x, area.top() + y)) else {
                    continue;
                };
                symbol.clear();
                symbol.push(KITTY_PLACEHOLDER);
                if x == 0 {
                    symbol.push(kitty_diacritic(y));
                    symbol.push(kitty_diacritic(0));
                    symbol.push(kitty_diacritic(id_extra));
                }
                cell.set_symbol(&symbol)
                    .set_fg(fg)
                    .set_diff_option(UNIT_WIDTH);
            }
        }
    }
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
    // Bounded to 1 frame in flight so the decoder paces cleanly and never piles
    // up untransmitted frames when the UI is busy.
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
    let has_kitty_shm = picker.protocol_type() == ProtocolType::Kitty
        && picker
            .capabilities()
            .contains(&Capability::KittySharedMemory);
    let (fps, max_dim) = effective_video_budget(&cfg, picker.protocol_type(), has_kitty_shm);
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
                    "-hwaccel",
                    "auto",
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
                .args([
                    "-v",
                    "error",
                    "-hwaccel",
                    "auto",
                    "-re",
                    "-stream_loop",
                    "-1",
                    "-i",
                ])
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
            let frame_res = tokio::task::spawn_blocking(move || {
                encode_video_frame(&picker_for_frame, width, height, rgb_bytes, current_size)
            })
            .await;

            if let Ok(Ok(content)) = frame_res
                && frame_tx
                    .send(VideoFrame {
                        generation,
                        content,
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

fn effective_video_budget(
    cfg: &PreviewConfig,
    proto: ProtocolType,
    has_kitty_shm: bool,
) -> (u32, u32) {
    let base_fps = cfg.video_fps.clamp(1, 60);
    if proto == ProtocolType::Kitty && !has_kitty_shm {
        (
            base_fps.min(INLINE_FALLBACK_MAX_FPS),
            cfg.video_max_width.clamp(160, INLINE_FALLBACK_MAX_DIM),
        )
    } else {
        (base_fps, cfg.video_max_width.clamp(160, 1920))
    }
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
) -> Result<VideoFrameContent> {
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

        let box_w = u32::from(cell_w) * font_w;
        let box_h = u32::from(cell_h) * font_h;
        let (pad_w, pad_h) = aspect_padded_dims(width, height, box_w, box_h);
        let caps = picker.capabilities();
        let is_tmux = picker.tmux_detected();

        #[cfg(target_os = "linux")]
        if caps.contains(&Capability::KittySharedMemory) {
            let rgba = pack_rgb_into_padded_rgba_bytes(&rgb_bytes, width, height, pad_w, pad_h)?;
            if let Ok(frame) = encode_kitty_shm_video_frame(&rgba, pad_w, pad_h, cell_size, is_tmux)
            {
                return Ok(VideoFrameContent::KittyDirect(frame));
            }
        }

        // Non-SHM fallback: transmit 24-bit RGB directly (`f=24`, 25% smaller than
        // RGBA) straight to stdout instead of going through `DynamicImage::to_rgba8`
        // + ratatui cell-buffer copies.
        #[cfg(not(target_os = "linux"))]
        if caps.contains(&Capability::KittySharedMemory) {
            let rgba = pack_rgb_into_padded_rgba_bytes(&rgb_bytes, width, height, pad_w, pad_h)?;
            let rgba_img = image::RgbaImage::from_raw(pad_w, pad_h, rgba)
                .ok_or_else(|| anyhow::anyhow!("failed to construct padded RGBA frame"))?;
            let kitty = ratatui_image::protocol::kitty::Kitty::new(
                DynamicImage::ImageRgba8(rgba_img),
                cell_size,
                VIDEO_KITTY_ID,
                is_tmux,
                caps.contains(&Capability::KittyCompression),
                true,
            )?;
            return Ok(VideoFrameContent::Protocol(Protocol::Kitty(kitty)));
        }

        let padded_rgb = pack_rgb_into_padded_rgb_bytes(&rgb_bytes, width, height, pad_w, pad_h)?;
        let transmit_seq =
            build_kitty_rgb_base64_seq(&padded_rgb, pad_w, pad_h, cell_size, is_tmux);
        return Ok(VideoFrameContent::KittyDirect(KittyVideoFrame {
            cell_size,
            transmit_seq: Some(transmit_seq),
            #[cfg(target_os = "linux")]
            shm_cleanup_path: None,
        }));
    }

    let Some(rgb) = RgbImage::from_raw(width, height, rgb_bytes) else {
        bail!("invalid RGB frame buffer length");
    };
    let dyn_img = DynamicImage::ImageRgb8(rgb);
    Ok(VideoFrameContent::Protocol(picker.new_protocol(
        dyn_img,
        pane_size,
        Resize::Scale(None),
    )?))
}

#[cfg(target_os = "linux")]
fn encode_kitty_shm_video_frame(
    rgba: &[u8],
    width: u32,
    height: u32,
    cell_size: Size,
    is_tmux: bool,
) -> Result<KittyVideoFrame> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let seq = SHM_FRAME_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let shm_file = format!("fex-v-{pid}-{seq}");
    let shm_name = format!("/{shm_file}");
    let shm_path = PathBuf::from("/dev/shm").join(&shm_file);

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&shm_path)?;
    if let Err(err) = file.write_all(rgba) {
        drop(file);
        let _ = std::fs::remove_file(&shm_path);
        return Err(err.into());
    }
    drop(file);

    let transmit_seq = build_kitty_shm_seq(&shm_name, width, height, cell_size, is_tmux);
    Ok(KittyVideoFrame {
        cell_size,
        transmit_seq: Some(transmit_seq),
        shm_cleanup_path: Some(shm_path),
    })
}

fn tmux_wrappers(is_tmux: bool) -> (&'static str, &'static str, &'static str) {
    if is_tmux {
        ("\x1bPtmux;", "\x1b\x1b", "\x1b\\")
    } else {
        ("", "\x1b", "")
    }
}

#[cfg(any(target_os = "linux", test))]
fn build_kitty_shm_seq(
    shm_name: &str,
    width: u32,
    height: u32,
    cell_size: Size,
    is_tmux: bool,
) -> String {
    let (start, escape, end) = tmux_wrappers(is_tmux);
    let mut seq = String::with_capacity(128);
    seq.push_str(start);
    let _ = write!(
        seq,
        "{escape}_Gq=2,i={VIDEO_KITTY_ID},a=T,U=1,f=32,t=s,s={width},v={height},c={},r={},m=0;",
        cell_size.width, cell_size.height
    );
    BASE64_STANDARD.encode_string(shm_name.as_bytes(), &mut seq);
    let _ = write!(seq, "{escape}\\");
    seq.push_str(end);
    seq
}

fn build_kitty_rgb_base64_seq(
    rgb: &[u8],
    width: u32,
    height: u32,
    cell_size: Size,
    is_tmux: bool,
) -> String {
    const CHARS_PER_CHUNK: usize = 4096;
    const RAW_CHUNK_BYTES: usize = (CHARS_PER_CHUNK / 4) * 3;

    let (start, escape, end) = tmux_wrappers(is_tmux);
    let chunks = rgb.chunks(RAW_CHUNK_BYTES);
    let chunk_count = chunks.len().max(1);
    let reserve = chunk_count * (CHARS_PER_CHUNK + 24) + 96;
    let mut seq = String::with_capacity(reserve);

    for (idx, chunk) in chunks.enumerate() {
        seq.push_str(start);
        if idx == 0 {
            let _ = write!(
                seq,
                "{escape}_Gq=2,i={VIDEO_KITTY_ID},a=T,U=1,f=24,t=d,s={width},v={height},c={},r={},",
                cell_size.width, cell_size.height
            );
        } else {
            let _ = write!(seq, "{escape}_Gq=2,");
        }
        let more = u8::from(idx + 1 < chunk_count);
        let _ = write!(seq, "m={more};");
        BASE64_STANDARD.encode_string(chunk, &mut seq);
        let _ = write!(seq, "{escape}\\");
        seq.push_str(end);
    }

    seq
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

fn pack_rgb_into_padded_rgba_bytes(
    rgb: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>> {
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
    Ok(out)
}

fn pack_rgb_into_padded_rgb_bytes(
    rgb: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>> {
    let expected = (src_w as usize) * (src_h as usize) * 3;
    if rgb.len() != expected || dst_w < src_w || dst_h < src_h {
        bail!("invalid frame dimensions for RGB packing");
    }
    if src_w == dst_w && src_h == dst_h {
        return Ok(rgb.to_vec());
    }
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 3];
    let src_stride = (src_w as usize) * 3;
    let dst_stride = (dst_w as usize) * 3;
    for y in 0..(src_h as usize) {
        let src_row = &rgb[y * src_stride..(y + 1) * src_stride];
        let dst_row = &mut out[y * dst_stride..y * dst_stride + src_stride];
        dst_row.copy_from_slice(src_row);
    }
    Ok(out)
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

#[inline]
fn kitty_diacritic(index: u16) -> char {
    *KITTY_DIACRITICS
        .get(usize::from(index))
        .unwrap_or(&KITTY_DIACRITICS[0])
}

/// Official Kitty Unicode placeholder row/column diacritic table.
static KITTY_DIACRITICS: [char; 297] = [
    '\u{305}',
    '\u{30D}',
    '\u{30E}',
    '\u{310}',
    '\u{312}',
    '\u{33D}',
    '\u{33E}',
    '\u{33F}',
    '\u{346}',
    '\u{34A}',
    '\u{34B}',
    '\u{34C}',
    '\u{350}',
    '\u{351}',
    '\u{352}',
    '\u{357}',
    '\u{35B}',
    '\u{363}',
    '\u{364}',
    '\u{365}',
    '\u{366}',
    '\u{367}',
    '\u{368}',
    '\u{369}',
    '\u{36A}',
    '\u{36B}',
    '\u{36C}',
    '\u{36D}',
    '\u{36E}',
    '\u{36F}',
    '\u{483}',
    '\u{484}',
    '\u{485}',
    '\u{486}',
    '\u{487}',
    '\u{592}',
    '\u{593}',
    '\u{594}',
    '\u{595}',
    '\u{597}',
    '\u{598}',
    '\u{599}',
    '\u{59C}',
    '\u{59D}',
    '\u{59E}',
    '\u{59F}',
    '\u{5A0}',
    '\u{5A1}',
    '\u{5A8}',
    '\u{5A9}',
    '\u{5AB}',
    '\u{5AC}',
    '\u{5AF}',
    '\u{5C4}',
    '\u{610}',
    '\u{611}',
    '\u{612}',
    '\u{613}',
    '\u{614}',
    '\u{615}',
    '\u{616}',
    '\u{617}',
    '\u{657}',
    '\u{658}',
    '\u{659}',
    '\u{65A}',
    '\u{65B}',
    '\u{65D}',
    '\u{65E}',
    '\u{6D6}',
    '\u{6D7}',
    '\u{6D8}',
    '\u{6D9}',
    '\u{6DA}',
    '\u{6DB}',
    '\u{6DC}',
    '\u{6DF}',
    '\u{6E0}',
    '\u{6E1}',
    '\u{6E2}',
    '\u{6E4}',
    '\u{6E7}',
    '\u{6E8}',
    '\u{6EB}',
    '\u{6EC}',
    '\u{730}',
    '\u{732}',
    '\u{733}',
    '\u{735}',
    '\u{736}',
    '\u{73A}',
    '\u{73D}',
    '\u{73F}',
    '\u{740}',
    '\u{741}',
    '\u{743}',
    '\u{745}',
    '\u{747}',
    '\u{749}',
    '\u{74A}',
    '\u{7EB}',
    '\u{7EC}',
    '\u{7ED}',
    '\u{7EE}',
    '\u{7EF}',
    '\u{7F0}',
    '\u{7F1}',
    '\u{7F3}',
    '\u{816}',
    '\u{817}',
    '\u{818}',
    '\u{819}',
    '\u{81B}',
    '\u{81C}',
    '\u{81D}',
    '\u{81E}',
    '\u{81F}',
    '\u{820}',
    '\u{821}',
    '\u{822}',
    '\u{823}',
    '\u{825}',
    '\u{826}',
    '\u{827}',
    '\u{829}',
    '\u{82A}',
    '\u{82B}',
    '\u{82C}',
    '\u{82D}',
    '\u{951}',
    '\u{953}',
    '\u{954}',
    '\u{F82}',
    '\u{F83}',
    '\u{F86}',
    '\u{F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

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
        let rgba = pack_rgb_into_padded_rgba_bytes(&rgb, 2, 1, 2, 2).unwrap();
        assert_eq!(&rgba[0..4], &[10, 20, 30, 255]);
        assert_eq!(&rgba[4..8], &[40, 50, 60, 255]);
        assert_eq!(&rgba[8..12], &[0, 0, 0, 0]);
        assert_eq!(&rgba[12..16], &[0, 0, 0, 0]);
    }

    #[test]
    fn kitty_direct_rgb_base64_encodes_f24_chunks_and_renders_placeholders() {
        let rgb = vec![12u8; 4 * 2 * 3];
        let seq = build_kitty_rgb_base64_seq(&rgb, 4, 2, Size::new(3, 2), false);
        assert!(seq.starts_with(&format!(
            "\x1b_Gq=2,i={VIDEO_KITTY_ID},a=T,U=1,f=24,t=d,s=4,v=2,c=3,r=2,m=0;"
        )));
        assert!(seq.ends_with("\x1b\\"));

        let area = Rect::new(2, 1, 5, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 6));
        KittyVideoWidget::new(Size::new(3, 2)).render(area, &mut buf);

        let cell00 = &buf[(2, 1)];
        assert_eq!(cell00.fg, Color::Rgb(0x7F, 0x00, 0x01));
        assert!(cell00.symbol().starts_with(KITTY_PLACEHOLDER));
        assert_eq!(cell00.symbol().chars().count(), 4);

        let cell10 = &buf[(3, 1)];
        assert_eq!(cell10.symbol(), "\u{10EEEE}");
        assert_eq!(cell10.fg, Color::Rgb(0x7F, 0x00, 0x01));

        // Outside the 3x2 video cell box remains untouched.
        assert_eq!(buf[(5, 1)].symbol(), " ");
        assert_eq!(buf[(2, 3)].symbol(), " ");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kitty_shm_video_frame_cleans_up_if_dropped_untransmitted_and_disarms_when_taken() {
        if !std::path::Path::new("/dev/shm").is_dir() {
            return;
        }
        let rgba = vec![255u8; 2 * 2 * 4];

        // Dropped before transmit -> SHM object is automatically unlinked.
        let frame1 = encode_kitty_shm_video_frame(&rgba, 2, 2, Size::new(2, 1), false).unwrap();
        let path1 = frame1.shm_cleanup_path.clone().unwrap();
        assert!(path1.exists());
        assert_eq!(std::fs::read(&path1).unwrap(), rgba);
        drop(frame1);
        assert!(!path1.exists());

        // Transmitted -> cleanup is disarmed so the terminal owns & unlinks it.
        let mut frame2 = encode_kitty_shm_video_frame(&rgba, 2, 2, Size::new(2, 1), false).unwrap();
        let path2 = frame2.shm_cleanup_path.clone().unwrap();
        let seq = frame2.take_transmit_seq().unwrap();
        assert!(seq.contains("f=32,t=s,s=2,v=2,c=2,r=1,m=0;"));
        drop(frame2);
        assert!(path2.exists());
        let _ = std::fs::remove_file(&path2);
    }

    #[test]
    fn video_budget_uses_full_fps_and_res_with_shm_and_throttles_base64_fallback() {
        let cfg = PreviewConfig::default();
        assert_eq!(cfg.video_fps, 30);
        assert_eq!(
            effective_video_budget(&cfg, ProtocolType::Kitty, true),
            (30, 1280)
        );
        assert_eq!(
            effective_video_budget(&cfg, ProtocolType::Kitty, false),
            (15, 640)
        );

        let hi = PreviewConfig {
            video_fps: 60,
            video_max_width: 1920,
            ..Default::default()
        };
        assert_eq!(
            effective_video_budget(&hi, ProtocolType::Kitty, true),
            (60, 1920)
        );
        assert_eq!(
            effective_video_budget(&hi, ProtocolType::Kitty, false),
            (15, 640)
        );
    }
}
