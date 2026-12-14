use std::fs;
use std::io::Write;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use image::GenericImageView;
use noto_sans_mono_bitmap::{FontWeight, RasterHeight, get_raster};
use ratatui::style::Color;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::config::ThemeConfig;
use crate::drop::paths_to_uri_list;
use crate::fs_entry::FileKind;
use crate::ops::encode_image_as_png;

const WIN_W: u32 = 360;
const PAD: i32 = 12;
const HEADER_H: i32 = 34;
const DRAG_ALL_H: i32 = 36;
const ROW_H: i32 = 42;
const ROW_GAP: i32 = 6;
const FOOTER_H: i32 = 24;
const MAX_VISIBLE_ROWS: usize = 8;
const THUMB_SIZE: u32 = 28;
const BTN_LEFT: u32 = 0x110;
const KEY_ESC: u32 = 1;
const KEY_Q: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    CloseButton,
    DragAll,
    Item(usize),
}

struct DragItem {
    path: PathBuf,
    name: String,
    kind: FileKind,
    thumb_rgba: Option<(u32, u32, Vec<u8>)>,
}

impl DragItem {
    fn from_path(path: PathBuf) -> Self {
        let abs = fs::canonicalize(&path).unwrap_or(path);
        let is_dir = abs.is_dir();
        let name = abs
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| abs.display().to_string());
        let kind = FileKind::classify(&abs, is_dir);
        let thumb_rgba = if kind == FileKind::Image {
            load_small_thumbnail(&abs)
        } else {
            None
        };
        Self {
            path: abs,
            name,
            kind,
            thumb_rgba,
        }
    }
}

fn load_small_thumbnail(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let thumb = img.thumbnail(THUMB_SIZE, THUMB_SIZE);
    let (w, h) = thumb.dimensions();
    Some((w, h, thumb.to_rgba8().into_raw()))
}

struct Palette {
    bg: [u8; 4],
    surface: [u8; 4],
    selected: [u8; 4],
    border: [u8; 4],
    accent: [u8; 4],
    fg: [u8; 4],
    muted: [u8; 4],
    dir: [u8; 4],
    image: [u8; 4],
    video: [u8; 4],
    audio: [u8; 4],
    archive: [u8; 4],
    pdf: [u8; 4],
    executable: [u8; 4],
}

impl Palette {
    fn from_theme(theme: &ThemeConfig) -> Self {
        Self {
            bg: color_to_rgba(theme.bg.unwrap_or(theme.modal_bg)),
            surface: color_to_rgba(theme.header_bg),
            selected: color_to_rgba(theme.selected_bg),
            border: color_to_rgba(theme.border),
            accent: color_to_rgba(theme.accent),
            fg: color_to_rgba(theme.fg),
            muted: color_to_rgba(theme.muted),
            dir: color_to_rgba(theme.dir),
            image: color_to_rgba(theme.image),
            video: color_to_rgba(theme.video),
            audio: color_to_rgba(theme.audio),
            archive: color_to_rgba(theme.archive),
            pdf: color_to_rgba(theme.pdf),
            executable: color_to_rgba(theme.executable),
        }
    }

    fn badge_for(&self, kind: FileKind) -> (&'static str, [u8; 4]) {
        match kind {
            FileKind::Directory => ("DIR", self.dir),
            FileKind::Image => ("IMG", self.image),
            FileKind::Video => ("VID", self.video),
            FileKind::Audio => ("AUD", self.audio),
            FileKind::Archive => ("ZIP", self.archive),
            FileKind::Pdf => ("PDF", self.pdf),
            FileKind::Binary => ("BIN", self.muted),
            FileKind::Text => ("TXT", self.executable),
        }
    }
}

pub fn color_to_rgba(color: Color) -> [u8; 4] {
    match color {
        Color::Rgb(r, g, b) => [r, g, b, 255],
        Color::Black => [24, 24, 30, 255],
        Color::Red => [204, 68, 82, 255],
        Color::Green => [120, 195, 120, 255],
        Color::Yellow => [235, 203, 139, 255],
        Color::Blue => [100, 149, 237, 255],
        Color::Magenta => [198, 138, 224, 255],
        Color::Cyan => [136, 192, 208, 255],
        Color::Gray => [165, 173, 186, 255],
        Color::DarkGray => [110, 118, 134, 255],
        Color::LightRed => [243, 139, 168, 255],
        Color::LightGreen => [166, 227, 161, 255],
        Color::LightYellow => [249, 226, 175, 255],
        Color::LightBlue => [137, 180, 250, 255],
        Color::LightMagenta => [245, 194, 231, 255],
        Color::LightCyan => [148, 226, 213, 255],
        Color::White => [230, 236, 245, 255],
        Color::Reset | Color::Indexed(_) => [205, 214, 244, 255],
    }
}

/// Pure-Rust little-endian ARGB8888 (`[b, g, r, a]`) pixel buffer for Wayland `wl_shm`.
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width as usize) * (height as usize) * 4],
        }
    }

    pub fn clear(&mut self, rgba: [u8; 4]) {
        for px in self.pixels.as_chunks_mut::<4>().0 {
            px[0] = rgba[2];
            px[1] = rgba[1];
            px[2] = rgba[0];
            px[3] = rgba[3];
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, rgba: [u8; 4], alpha: u8) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 || alpha == 0 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let a = ((alpha as u32) * (rgba[3] as u32)) / 255;
        let inv = 255 - a;
        let dst_b = self.pixels[idx] as u32;
        let dst_g = self.pixels[idx + 1] as u32;
        let dst_r = self.pixels[idx + 2] as u32;

        self.pixels[idx] = ((rgba[2] as u32 * a + dst_b * inv) / 255) as u8;
        self.pixels[idx + 1] = ((rgba[1] as u32 * a + dst_g * inv) / 255) as u8;
        self.pixels[idx + 2] = ((rgba[0] as u32 * a + dst_r * inv) / 255) as u8;
        self.pixels[idx + 3] = 255;
    }

    pub fn fill_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        radius: i32,
        rgba: [u8; 4],
    ) {
        let r = radius.min(w / 2).min(h / 2).max(0);
        let r2 = (r * r) as f32;
        for py in y..(y + h) {
            for px in x..(x + w) {
                let inside = if px < x + r && py < y + r {
                    let dx = (x + r - px) as f32 - 0.5;
                    let dy = (y + r - py) as f32 - 0.5;
                    dx * dx + dy * dy <= r2
                } else if px >= x + w - r && py < y + r {
                    let dx = (px - (x + w - r)) as f32 + 0.5;
                    let dy = (y + r - py) as f32 - 0.5;
                    dx * dx + dy * dy <= r2
                } else if px < x + r && py >= y + h - r {
                    let dx = (x + r - px) as f32 - 0.5;
                    let dy = (py - (y + h - r)) as f32 + 0.5;
                    dx * dx + dy * dy <= r2
                } else if px >= x + w - r && py >= y + h - r {
                    let dx = (px - (x + w - r)) as f32 + 0.5;
                    let dy = (py - (y + h - r)) as f32 + 0.5;
                    dx * dx + dy * dy <= r2
                } else {
                    true
                };
                if inside {
                    self.blend_pixel(px, py, rgba, 255);
                }
            }
        }
    }

    pub fn stroke_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        radius: i32,
        rgba: [u8; 4],
    ) {
        let r = radius.min(w / 2).min(h / 2).max(0);
        let r_outer = r as f32;
        let r_inner = (r - 1).max(0) as f32;
        for py in y..(y + h) {
            for px in x..(x + w) {
                let on_edge = if px < x + r && py < y + r {
                    let dx = (x + r - px) as f32 - 0.5;
                    let dy = (y + r - py) as f32 - 0.5;
                    let d = (dx * dx + dy * dy).sqrt();
                    d <= r_outer && d >= r_inner
                } else if px >= x + w - r && py < y + r {
                    let dx = (px - (x + w - r)) as f32 + 0.5;
                    let dy = (y + r - py) as f32 - 0.5;
                    let d = (dx * dx + dy * dy).sqrt();
                    d <= r_outer && d >= r_inner
                } else if px < x + r && py >= y + h - r {
                    let dx = (x + r - px) as f32 - 0.5;
                    let dy = (py - (y + h - r)) as f32 + 0.5;
                    let d = (dx * dx + dy * dy).sqrt();
                    d <= r_outer && d >= r_inner
                } else if px >= x + w - r && py >= y + h - r {
                    let dx = (px - (x + w - r)) as f32 + 0.5;
                    let dy = (py - (y + h - r)) as f32 + 0.5;
                    let d = (dx * dx + dy * dy).sqrt();
                    d <= r_outer && d >= r_inner
                } else {
                    px == x || px == x + w - 1 || py == y || py == y + h - 1
                };
                if on_edge {
                    self.blend_pixel(px, py, rgba, 255);
                }
            }
        }
    }

    pub fn draw_text(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        weight: FontWeight,
        rgba: [u8; 4],
        max_width: i32,
    ) {
        let height = RasterHeight::Size16;
        let mut cursor_x = x;
        let limit_x = x + max_width;

        for ch in text.chars() {
            let raster = get_raster(ch, weight, height).or_else(|| get_raster('?', weight, height));
            let Some(glyph) = raster else { continue };

            let advance = glyph.width() as i32;
            if cursor_x + advance > limit_x {
                // Draw trailing ellipsis dots if clipped.
                if let Some(dot) = get_raster('.', weight, height) {
                    let dot_w = dot.width() as i32;
                    for step in 0..2 {
                        let dx = (limit_x - (2 - step) * dot_w).max(x);
                        for (row_i, row) in dot.rows().enumerate() {
                            for (col_i, &intensity) in row.iter().enumerate() {
                                self.blend_pixel(
                                    dx + col_i as i32,
                                    y + row_i as i32,
                                    rgba,
                                    intensity,
                                );
                            }
                        }
                    }
                }
                break;
            }

            for (row_i, row) in glyph.rows().enumerate() {
                for (col_i, &intensity) in row.iter().enumerate() {
                    if intensity > 0 {
                        self.blend_pixel(
                            cursor_x + col_i as i32,
                            y + row_i as i32,
                            rgba,
                            intensity,
                        );
                    }
                }
            }
            cursor_x += advance;
        }
    }

    pub fn blit_rgba(&mut self, dst_x: i32, dst_y: i32, src_w: u32, src_h: u32, src: &[u8]) {
        for sy in 0..src_h {
            for sx in 0..src_w {
                let idx = ((sy as usize) * (src_w as usize) + (sx as usize)) * 4;
                if idx + 3 < src.len() {
                    let rgba = [src[idx], src[idx + 1], src[idx + 2], src[idx + 3]];
                    self.blend_pixel(dst_x + sx as i32, dst_y + sy as i32, rgba, rgba[3]);
                }
            }
        }
    }
}

struct LayoutMetrics {
    width: u32,
    height: u32,
    visible_rows: usize,
    list_top_y: i32,
    close_rect: (i32, i32, i32, i32),
    drag_all_rect: Option<(i32, i32, i32, i32)>,
}

impl LayoutMetrics {
    fn compute(item_count: usize) -> Self {
        let has_drag_all = item_count > 1;
        let visible_rows = item_count.clamp(1, MAX_VISIBLE_ROWS);
        let close_rect = (WIN_W as i32 - PAD - 24, PAD + 3, 24, 24);
        let mut y = PAD + HEADER_H;
        let drag_all_rect = if has_drag_all {
            let rect = (PAD, y, WIN_W as i32 - PAD * 2, DRAG_ALL_H);
            y += DRAG_ALL_H + ROW_GAP;
            Some(rect)
        } else {
            None
        };
        let list_top_y = y;
        let rows_h = (visible_rows as i32) * ROW_H + ((visible_rows as i32 - 1).max(0)) * ROW_GAP;
        let total_h = (list_top_y + rows_h + PAD + FOOTER_H) as u32;
        Self {
            width: WIN_W,
            height: total_h,
            visible_rows,
            list_top_y,
            close_rect,
            drag_all_rect,
        }
    }

    fn row_rect(&self, visible_idx: usize) -> (i32, i32, i32, i32) {
        let y = self.list_top_y + (visible_idx as i32) * (ROW_H + ROW_GAP);
        (PAD, y, self.width as i32 - PAD * 2, ROW_H)
    }

    fn hit_test(
        &self,
        x: f64,
        y: f64,
        scroll_offset: usize,
        total_items: usize,
    ) -> Option<HitTarget> {
        let px = x as i32;
        let py = y as i32;
        if point_in_rect(px, py, self.close_rect) {
            return Some(HitTarget::CloseButton);
        }
        if let Some(rect) = self.drag_all_rect
            && point_in_rect(px, py, rect)
        {
            return Some(HitTarget::DragAll);
        }
        for vis in 0..self.visible_rows {
            let idx = scroll_offset + vis;
            if idx >= total_items {
                break;
            }
            if point_in_rect(px, py, self.row_rect(vis)) {
                return Some(HitTarget::Item(idx));
            }
        }
        None
    }
}

fn point_in_rect(px: i32, py: i32, (x, y, w, h): (i32, i32, i32, i32)) -> bool {
    px >= x && px < x + w && py >= y && py < y + h
}

/// Generates the exact payload bytes for a Wayland `wl_data_source::Event::Send` request.
pub fn payload_for_mime(paths: &[PathBuf], mime: &str) -> Result<Vec<u8>> {
    match mime {
        "text/uri-list" => Ok(paths_to_uri_list(paths).into_bytes()),
        "x-special/gnome-copied-files" => {
            let mut body = String::from("copy\n");
            for line in paths_to_uri_list(paths).lines() {
                body.push_str(line);
                body.push('\n');
            }
            if body.ends_with('\n') {
                body.pop();
            }
            Ok(body.into_bytes())
        }
        "text/plain" | "text/plain;charset=utf-8" | "UTF8_STRING" => {
            let joined = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            Ok(joined.into_bytes())
        }
        "image/png" => {
            let first = paths.first().context("no image path for image/png")?;
            encode_image_as_png(first)
        }
        other => bail!("unsupported MIME type '{other}'"),
    }
}

fn render_window_canvas(
    layout: &LayoutMetrics,
    items: &[DragItem],
    palette: &Palette,
    hovered: Option<HitTarget>,
    scroll_offset: usize,
    dragging: bool,
) -> Canvas {
    let mut canvas = Canvas::new(layout.width, layout.height);
    canvas.clear(palette.bg);
    canvas.stroke_rounded_rect(
        0,
        0,
        layout.width as i32,
        layout.height as i32,
        8,
        palette.border,
    );

    // Header
    let title = format!("fex drag ({})", items.len());
    canvas.draw_text(
        PAD + 2,
        PAD + 8,
        &title,
        FontWeight::Bold,
        palette.accent,
        layout.width as i32 - PAD * 2 - 34,
    );

    // Close [x] button
    let (cx, cy, cw, ch) = layout.close_rect;
    let close_bg = if hovered == Some(HitTarget::CloseButton) {
        palette.selected
    } else {
        palette.surface
    };
    let close_border = if hovered == Some(HitTarget::CloseButton) {
        palette.accent
    } else {
        palette.border
    };
    canvas.fill_rounded_rect(cx, cy, cw, ch, 5, close_bg);
    canvas.stroke_rounded_rect(cx, cy, cw, ch, 5, close_border);
    canvas.draw_text(cx + 7, cy + 4, "x", FontWeight::Bold, palette.fg, 14);

    // Drag All button (when 2+ files)
    if let Some((dx, dy, dw, dh)) = layout.drag_all_rect {
        let is_hov = hovered == Some(HitTarget::DragAll);
        let fill = if is_hov {
            palette.selected
        } else {
            palette.surface
        };
        let border = if is_hov {
            palette.accent
        } else {
            palette.border
        };
        canvas.fill_rounded_rect(dx, dy, dw, dh, 6, fill);
        canvas.stroke_rounded_rect(dx, dy, dw, dh, 6, border);
        let label = format!(":: Drag All ({} items)", items.len());
        canvas.draw_text(
            dx + 12,
            dy + 10,
            &label,
            FontWeight::Bold,
            palette.accent,
            dw - 24,
        );
    }

    // Individual draggable file rows
    for vis in 0..layout.visible_rows {
        let idx = scroll_offset + vis;
        let Some(item) = items.get(idx) else { break };
        let (rx, ry, rw, rh) = layout.row_rect(vis);
        let is_hov = hovered == Some(HitTarget::Item(idx));
        let fill = if is_hov {
            palette.selected
        } else {
            palette.surface
        };
        let border = if is_hov {
            palette.accent
        } else {
            palette.border
        };
        canvas.fill_rounded_rect(rx, ry, rw, rh, 6, fill);
        canvas.stroke_rounded_rect(rx, ry, rw, rh, 6, border);

        if let Some((tw, th, ref rgba)) = item.thumb_rgba {
            let tx = rx + 8 + ((THUMB_SIZE.saturating_sub(tw)) / 2) as i32;
            let ty = ry + (rh - th as i32) / 2;
            canvas.blit_rgba(tx, ty, tw, th, rgba);
        } else {
            let (badge, badge_color) = palette.badge_for(item.kind);
            canvas.fill_rounded_rect(rx + 8, ry + 9, 32, 24, 4, palette.bg);
            canvas.stroke_rounded_rect(rx + 8, ry + 9, 32, 24, 4, badge_color);
            canvas.draw_text(rx + 12, ry + 14, badge, FontWeight::Bold, badge_color, 26);
        }

        canvas.draw_text(
            rx + 48,
            ry + 13,
            &item.name,
            FontWeight::Regular,
            palette.fg,
            rw - 58,
        );
    }

    // Footer status
    let footer_y = layout.height as i32 - FOOTER_H + 3;
    let footer_text = if dragging {
        "Drop into target window...".to_string()
    } else if items.len() > layout.visible_rows {
        format!(
            "Drag item out | {}-{}/{} | Esc close",
            scroll_offset + 1,
            (scroll_offset + layout.visible_rows).min(items.len()),
            items.len()
        )
    } else {
        "Grab & drag item out | Esc / q close".to_string()
    };
    canvas.draw_text(
        PAD + 2,
        footer_y,
        &footer_text,
        FontWeight::Regular,
        palette.muted,
        layout.width as i32 - PAD * 2,
    );

    canvas
}

fn render_drag_icon_canvas(label: &str, palette: &Palette) -> Canvas {
    let w = 220u32;
    let h = 36u32;
    let mut canvas = Canvas::new(w, h);
    canvas.clear(palette.selected);
    canvas.stroke_rounded_rect(0, 0, w as i32, h as i32, 8, palette.accent);
    canvas.draw_text(10, 10, label, FontWeight::Bold, palette.fg, w as i32 - 20);
    canvas
}

struct ActiveDrag {
    _source: wl_data_source::WlDataSource,
    _icon_surface: wl_surface::WlSurface,
    paths: Vec<PathBuf>,
    drop_performed: bool,
}

struct DragApp {
    items: Vec<DragItem>,
    palette: Palette,
    layout: LayoutMetrics,
    keep_open: bool,
    running: bool,
    configured: bool,
    needs_redraw: bool,
    hovered: Option<HitTarget>,
    scroll_offset: usize,
    pointer_pos: (f64, f64),

    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,

    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,

    active_drag: Option<ActiveDrag>,
    last_data_offer: Option<wl_data_offer::WlDataOffer>,
}

impl DragApp {
    fn attach_canvas(
        shm: &wl_shm::WlShm,
        surface: &wl_surface::WlSurface,
        canvas: &Canvas,
        qh: &QueueHandle<Self>,
    ) -> Result<()> {
        let mut file = tempfile::tempfile().context("failed to create SHM backing file")?;
        file.write_all(&canvas.pixels)?;
        file.flush()?;

        let size = canvas.pixels.len() as i32;
        let stride = (canvas.width * 4) as i32;
        let pool = shm.create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(
            0,
            canvas.width as i32,
            canvas.height as i32,
            stride,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();

        surface.attach(Some(&buffer), 0, 0);
        if surface.version() >= 4 {
            surface.damage_buffer(0, 0, canvas.width as i32, canvas.height as i32);
        } else {
            surface.damage(0, 0, canvas.width as i32, canvas.height as i32);
        }
        surface.commit();
        Ok(())
    }

    fn redraw(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let (Some(shm), Some(surface)) = (self.shm.as_ref(), self.surface.as_ref()) else {
            return;
        };
        let canvas = render_window_canvas(
            &self.layout,
            &self.items,
            &self.palette,
            self.hovered,
            self.scroll_offset,
            self.active_drag.is_some(),
        );
        let _ = Self::attach_canvas(shm, surface, &canvas, qh);
        self.needs_redraw = false;
    }

    fn start_drag_for(
        &mut self,
        paths: Vec<PathBuf>,
        label: &str,
        serial: u32,
        qh: &QueueHandle<Self>,
    ) {
        let (Some(ddm), Some(dd), Some(origin), Some(comp), Some(shm)) = (
            self.data_device_manager.as_ref(),
            self.data_device.as_ref(),
            self.surface.as_ref(),
            self.compositor.as_ref(),
            self.shm.as_ref(),
        ) else {
            return;
        };

        let source = ddm.create_data_source(qh, ());
        source.offer("text/uri-list".to_string());
        source.offer("x-special/gnome-copied-files".to_string());
        source.offer("text/plain;charset=utf-8".to_string());
        source.offer("text/plain".to_string());
        if paths.len() == 1
            && !paths[0].is_dir()
            && FileKind::classify(&paths[0], false) == FileKind::Image
        {
            source.offer("image/png".to_string());
        }
        source.set_actions(
            wl_data_device_manager::DndAction::Copy | wl_data_device_manager::DndAction::Move,
        );

        let icon_surface = comp.create_surface(qh, ());
        let icon_canvas = render_drag_icon_canvas(label, &self.palette);
        let _ = Self::attach_canvas(shm, &icon_surface, &icon_canvas, qh);

        dd.start_drag(Some(&source), origin, Some(&icon_surface), serial);

        self.active_drag = Some(ActiveDrag {
            _source: source,
            _icon_surface: icon_surface,
            paths,
            drop_performed: false,
        });
        self.needs_redraw = true;
    }
}

pub fn run_drag_window(paths: Vec<PathBuf>, theme: &ThemeConfig, keep_open: bool) -> Result<()> {
    let items: Vec<DragItem> = paths
        .into_iter()
        .filter(|p| p.exists() || fs::symlink_metadata(p).is_ok())
        .map(DragItem::from_path)
        .collect();

    if items.is_empty() {
        bail!("no existing files provided to fex --drag");
    }

    let conn = Connection::connect_to_env()
        .context("failed to connect to Wayland display (is WAYLAND_DISPLAY set?)")?;
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    let layout = LayoutMetrics::compute(items.len());
    let mut state = DragApp {
        items,
        palette: Palette::from_theme(theme),
        layout,
        keep_open,
        running: true,
        configured: false,
        needs_redraw: false,
        hovered: None,
        scroll_offset: 0,
        pointer_pos: (0.0, 0.0),
        compositor: None,
        shm: None,
        wm_base: None,
        seat: None,
        data_device_manager: None,
        data_device: None,
        pointer: None,
        keyboard: None,
        surface: None,
        xdg_surface: None,
        toplevel: None,
        active_drag: None,
        last_data_offer: None,
    };

    // Roundtrip 1: bind globals. Roundtrip 2: receive seat capabilities & data device.
    event_queue.roundtrip(&mut state)?;
    if let (Some(ddm), Some(seat)) = (state.data_device_manager.as_ref(), state.seat.as_ref()) {
        state.data_device = Some(ddm.get_data_device(seat, &qh, ()));
    }
    event_queue.roundtrip(&mut state)?;

    let compositor = state
        .compositor
        .clone()
        .context("Wayland compositor missing wl_compositor")?;
    let wm_base = state
        .wm_base
        .clone()
        .context("Wayland compositor missing xdg_wm_base")?;
    if state.shm.is_none() {
        bail!("Wayland compositor missing wl_shm");
    }

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_app_id("fex-drag".to_string());
    toplevel.set_title("fex drag".to_string());
    toplevel.set_min_size(state.layout.width as i32, state.layout.height as i32);
    toplevel.set_max_size(state.layout.width as i32, state.layout.height as i32);
    surface.commit();

    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel);

    while state.running {
        event_queue.blocking_dispatch(&mut state)?;
        if state.needs_redraw && state.running {
            state.redraw(&qh);
        }
    }

    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, ()> for DragApp {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(5), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "wl_data_device_manager" => {
                    state.data_device_manager = Some(registry.bind(name, version.min(3), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for DragApp {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for DragApp {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            xdg_surface.set_window_geometry(
                0,
                0,
                state.layout.width as i32,
                state.layout.height as i32,
            );
            state.configured = true;
            state.redraw(qh);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for DragApp {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, xdg_toplevel::Event::Close) {
            state.running = false;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for DragApp {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for DragApp {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_pos = (surface_x, surface_y);
                let next = state.layout.hit_test(
                    surface_x,
                    surface_y,
                    state.scroll_offset,
                    state.items.len(),
                );
                if next != state.hovered {
                    state.hovered = next;
                    state.needs_redraw = true;
                }
            }
            wl_pointer::Event::Leave { .. } => {
                if state.hovered.take().is_some() {
                    state.needs_redraw = true;
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                let max_scroll = state.items.len().saturating_sub(state.layout.visible_rows);
                if max_scroll > 0 {
                    if value > 0.0 && state.scroll_offset < max_scroll {
                        state.scroll_offset += 1;
                        state.needs_redraw = true;
                    } else if value < 0.0 && state.scroll_offset > 0 {
                        state.scroll_offset -= 1;
                        state.needs_redraw = true;
                    }
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if button == BTN_LEFT => {
                let (x, y) = state.pointer_pos;
                match state
                    .layout
                    .hit_test(x, y, state.scroll_offset, state.items.len())
                {
                    Some(HitTarget::CloseButton) => {
                        state.running = false;
                    }
                    Some(HitTarget::DragAll) => {
                        let paths: Vec<PathBuf> =
                            state.items.iter().map(|i| i.path.clone()).collect();
                        let label = format!("{} files", paths.len());
                        state.start_drag_for(paths, &label, serial, qh);
                    }
                    Some(HitTarget::Item(idx)) => {
                        if let Some(item) = state.items.get(idx) {
                            let paths = vec![item.path.clone()];
                            let label = item.name.clone();
                            state.start_drag_for(paths, &label, serial, qh);
                        }
                    }
                    None => {}
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Released),
                ..
            } if button == BTN_LEFT => {
                // During an accepted Wayland drag the compositor owns the pointer grab
                // and delivers DataSource events instead of Button::Released; receiving
                // Released here means the compositor did not start a drag session.
                if let Some(ref drag) = state.active_drag
                    && !drag.drop_performed
                {
                    state.active_drag = None;
                    state.needs_redraw = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for DragApp {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
            && matches!(key, KEY_ESC | KEY_Q)
        {
            state.running = false;
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for DragApp {
    fn event(
        state: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if let Some(ref drag) = state.active_drag {
                    let paths = drag.paths.clone();
                    std::thread::spawn(move || {
                        let mut file = fs::File::from(fd);
                        if let Ok(bytes) = payload_for_mime(&paths, &mime_type) {
                            let _ = file.write_all(&bytes);
                        }
                    });
                }
            }
            wl_data_source::Event::DndDropPerformed => {
                if let Some(ref mut drag) = state.active_drag {
                    drag.drop_performed = true;
                }
            }
            wl_data_source::Event::DndFinished => {
                state.active_drag = None;
                if !state.keep_open {
                    state.running = false;
                } else {
                    state.needs_redraw = true;
                }
            }
            wl_data_source::Event::Cancelled => {
                let was_dropped = state.active_drag.as_ref().is_some_and(|d| d.drop_performed);
                state.active_drag = None;
                if was_dropped && !state.keep_open {
                    state.running = false;
                } else {
                    state.needs_redraw = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for DragApp {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            buffer.destroy();
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for DragApp {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                if let Some(old) = state.last_data_offer.replace(id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Selection { id: None } => {
                if let Some(old) = state.last_data_offer.take() {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    event_created_child!(DragApp, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

delegate_noop!(DragApp: ignore wl_compositor::WlCompositor);
delegate_noop!(DragApp: ignore wl_shm::WlShm);
delegate_noop!(DragApp: ignore wl_shm_pool::WlShmPool);
delegate_noop!(DragApp: ignore wl_surface::WlSurface);
delegate_noop!(DragApp: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(DragApp: ignore wl_data_offer::WlDataOffer);

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn renders_themed_canvas_and_hits_rows_accurately() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("alpha.txt");
        let b = dir.path().join("beta.png");
        fs::write(&a, "hello").unwrap();
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([40, 120, 220]));
        img.save(&b).unwrap();

        let items = vec![DragItem::from_path(a), DragItem::from_path(b)];
        assert!(items[1].thumb_rgba.is_some());

        let layout = LayoutMetrics::compute(items.len());
        assert!(layout.drag_all_rect.is_some());

        let (cx, cy, _, _) = layout.close_rect;
        assert_eq!(
            layout.hit_test(cx as f64 + 2.0, cy as f64 + 2.0, 0, items.len()),
            Some(HitTarget::CloseButton)
        );
        let (dx, dy, _, _) = layout.drag_all_rect.unwrap();
        assert_eq!(
            layout.hit_test(dx as f64 + 5.0, dy as f64 + 5.0, 0, items.len()),
            Some(HitTarget::DragAll)
        );
        let (rx, ry, _, _) = layout.row_rect(1);
        assert_eq!(
            layout.hit_test(rx as f64 + 5.0, ry as f64 + 5.0, 0, items.len()),
            Some(HitTarget::Item(1))
        );

        let theme = ThemeConfig {
            modal_bg: Color::Rgb(16, 20, 30),
            accent: Color::Rgb(137, 180, 250),
            ..Default::default()
        };
        let palette = Palette::from_theme(&theme);
        let canvas = render_window_canvas(
            &layout,
            &items,
            &palette,
            Some(HitTarget::Item(0)),
            0,
            false,
        );
        assert_eq!(
            canvas.pixels.len(),
            (layout.width * layout.height * 4) as usize
        );
        // Verify background pixel matches BGR(30, 20, 16, 255) inside non-border margin.
        let sample_idx = ((5 * layout.width + 5) * 4) as usize;
        assert_eq!(
            &canvas.pixels[sample_idx..sample_idx + 4],
            &[30, 20, 16, 255]
        );
    }

    #[test]
    fn encodes_all_drag_mime_payloads() {
        let dir = TempDir::new().unwrap();
        let img_path = dir.path().join("pic.jpg");
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([200, 100, 50]));
        img.save(&img_path).unwrap();

        let paths = vec![img_path.clone()];

        let uri = String::from_utf8(payload_for_mime(&paths, "text/uri-list").unwrap()).unwrap();
        assert!(uri.starts_with("file://"));
        assert!(uri.ends_with("\r\n"));

        let gnome =
            String::from_utf8(payload_for_mime(&paths, "x-special/gnome-copied-files").unwrap())
                .unwrap();
        assert!(gnome.starts_with("copy\nfile://"));

        let plain =
            String::from_utf8(payload_for_mime(&paths, "text/plain;charset=utf-8").unwrap())
                .unwrap();
        assert!(plain.ends_with("pic.jpg"));

        let png = payload_for_mime(&paths, "image/png").unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn data_device_handles_data_offer_child_creation() {
        let (client_sock, _server_sock) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client_sock).unwrap();
        let queue = conn.new_event_queue::<DragApp>();
        let qh = queue.handle();
        let _data = <DragApp as Dispatch<wl_data_device::WlDataDevice, ()>>::event_created_child(
            wl_data_device::EVT_DATA_OFFER_OPCODE,
            &qh,
        );
    }
}
