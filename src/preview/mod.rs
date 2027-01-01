pub mod archive;
pub mod media;
pub mod text;
pub mod video_player;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{PreviewConfig, SyntaxColorConfig, ThemeConfig, executable_on_path};
use crate::fs_entry::{
    FileEntry, FileKind, SortMode, format_permissions, format_size, format_time, read_dir_entries,
};
use crate::preview::archive::{ArchivePreview, load_archive_preview};
use crate::preview::media::{
    AudioMeta, ImageMeta, VideoMeta, extract_audio_cover, extract_pdf_text,
    extract_video_thumbnail, load_audio, load_image, probe_audio_metadata, probe_pdf_pages,
    probe_video_metadata, render_pdf_page_image,
};
use crate::preview::text::{
    TextPreview, TextPreviewOutcome, load_text_preview, load_text_preview_from_bytes,
};
use crate::remote::SshSession;

const DIR_PREVIEW_LIMIT: usize = 200;

#[derive(Clone)]
pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
    pub kind: FileKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub show_hidden: bool,
    pub sort_mode: SortMode,
    pub remote: Option<Arc<SshSession>>,
    pub remote_max_preview_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct FileMetaSummary {
    pub name: String,
    pub kind: &'static str,
    pub size: String,
    pub permissions: String,
    pub modified: String,
    pub symlink_target: Option<String>,
}

impl FileMetaSummary {
    pub fn from_entry(entry: &FileEntry) -> Self {
        Self {
            name: entry.name.clone(),
            kind: entry.kind.label(),
            size: format_size(entry.size),
            permissions: format_permissions(entry.mode, entry.is_dir, entry.is_symlink),
            modified: format_time(entry.modified),
            symlink_target: entry
                .symlink_target
                .as_ref()
                .map(|p| p.display().to_string()),
        }
    }
}

pub enum PreviewContent {
    Directory(Vec<FileEntry>),
    Text(TextPreview),
    Archive(ArchivePreview),
    Image {
        protocol: StatefulProtocol,
        meta: ImageMeta,
    },
    Video {
        protocol: Option<StatefulProtocol>,
        meta: VideoMeta,
        hint: Option<String>,
    },
    Audio {
        protocol: Option<StatefulProtocol>,
        meta: AudioMeta,
        hint: Option<String>,
    },
    Pdf {
        protocol: Option<StatefulProtocol>,
        page_count: Option<u32>,
        text_fallback: Option<String>,
        hint: Option<String>,
    },
    Metadata(FileMetaSummary),
    Error(String),
}

pub struct PreviewResult {
    pub generation: u64,
    pub content: PreviewContent,
}

pub fn spawn_preview_worker(
    picker: Picker,
    preview_cfg: Arc<RwLock<PreviewConfig>>,
    syntax_ctx: Arc<RwLock<(ThemeConfig, SyntaxColorConfig)>>,
) -> (
    mpsc::UnboundedSender<PreviewRequest>,
    mpsc::UnboundedReceiver<PreviewResult>,
) {
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<PreviewRequest>();
    let (res_tx, res_rx) = mpsc::unbounded_channel::<PreviewResult>();

    tokio::spawn(async move {
        let mut active_task: Option<JoinHandle<()>> = None;

        while let Some(req) = req_rx.recv().await {
            let mut latest = req;
            while let Ok(newer) = req_rx.try_recv() {
                latest = newer;
            }

            if let Some(handle) = active_task.take() {
                handle.abort();
            }

            let picker_clone = picker.clone();
            let cfg_clone = preview_cfg.read().map(|c| c.clone()).unwrap_or_default();
            let (theme_clone, syntax_clone) = syntax_ctx
                .read()
                .map(|c| c.clone())
                .unwrap_or_else(|_| (ThemeConfig::default(), SyntaxColorConfig::default()));
            let res_tx_clone = res_tx.clone();

            active_task = Some(tokio::spawn(async move {
                if (latest.remote.is_some()
                    || matches!(
                        latest.kind,
                        FileKind::Image | FileKind::Video | FileKind::Audio | FileKind::Pdf
                    ))
                    && cfg_clone.debounce_ms > 0
                {
                    tokio::time::sleep(Duration::from_millis(cfg_clone.debounce_ms)).await;
                }

                let content =
                    generate_preview(&latest, picker_clone, cfg_clone, theme_clone, syntax_clone)
                        .await;
                let _ = res_tx_clone.send(PreviewResult {
                    generation: latest.generation,
                    content,
                });
            }));
        }

        if let Some(handle) = active_task {
            handle.abort();
        }
    });

    (req_tx, res_rx)
}

async fn generate_preview(
    req: &PreviewRequest,
    picker: Picker,
    preview_cfg: PreviewConfig,
    ui_theme: ThemeConfig,
    syntax_colors: SyntaxColorConfig,
) -> PreviewContent {
    if let Some(ref session) = req.remote {
        return generate_remote_preview(req, session, picker, preview_cfg, ui_theme, syntax_colors)
            .await;
    }

    let path = req.path.clone();

    match req.kind {
        FileKind::Directory => {
            let show_hidden = req.show_hidden;
            let sort_mode = req.sort_mode;
            match tokio::task::spawn_blocking(move || {
                let mut entries = read_dir_entries(&path, show_hidden, sort_mode)?;
                entries.truncate(DIR_PREVIEW_LIMIT);
                Ok::<_, anyhow::Error>(entries)
            })
            .await
            {
                Ok(Ok(entries)) => PreviewContent::Directory(entries),
                Ok(Err(e)) => PreviewContent::Error(format!("{e}")),
                Err(e) => PreviewContent::Error(format!("preview task failed: {e}")),
            }
        }
        FileKind::Text => {
            let path_for_meta = path.clone();
            match tokio::task::spawn_blocking(move || {
                load_text_preview(&path, &preview_cfg, &ui_theme, &syntax_colors)
            })
            .await
            {
                Ok(Ok(TextPreviewOutcome::Text(tp))) => PreviewContent::Text(tp),
                Ok(Ok(TextPreviewOutcome::Binary)) => metadata_fallback(path_for_meta).await,
                Ok(Err(e)) => PreviewContent::Error(format!("{e}")),
                Err(e) => PreviewContent::Error(format!("preview task failed: {e}")),
            }
        }
        FileKind::Archive => {
            let path_for_meta = path.clone();
            match tokio::task::spawn_blocking(move || load_archive_preview(&path)).await {
                Ok(Ok(archive)) => PreviewContent::Archive(archive),
                _ => metadata_fallback(path_for_meta).await,
            }
        }
        FileKind::Image => {
            match tokio::task::spawn_blocking(move || {
                let (img, meta) = load_image(&path)?;
                let protocol = picker.new_resize_protocol(img);
                Ok::<_, anyhow::Error>((protocol, meta))
            })
            .await
            {
                Ok(Ok((protocol, meta))) => PreviewContent::Image { protocol, meta },
                Ok(Err(e)) => PreviewContent::Error(format!("Image decode error: {e}")),
                Err(e) => PreviewContent::Error(format!("preview task failed: {e}")),
            }
        }
        FileKind::Video => {
            let has_ffmpeg = executable_on_path("ffmpeg");
            let has_ffprobe = executable_on_path("ffprobe");
            let meta = if has_ffprobe {
                probe_video_metadata(&path).await.unwrap_or_default()
            } else {
                VideoMeta::default()
            };
            let protocol = if has_ffmpeg {
                match extract_video_thumbnail(&path, meta.duration_secs).await {
                    Ok(thumb_path) => tokio::task::spawn_blocking(move || {
                        let (img, _) = load_image(&thumb_path)?;
                        Ok::<_, anyhow::Error>(picker.new_resize_protocol(img))
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok()),
                    Err(_) => None,
                }
            } else {
                None
            };
            let hint = if !has_ffmpeg {
                Some("Install ffmpeg for inline video thumbnails and metadata".to_string())
            } else {
                None
            };
            PreviewContent::Video {
                protocol,
                meta,
                hint,
            }
        }
        FileKind::Audio => {
            let audio_path = path.clone();
            let picker_builtin = picker.clone();
            let builtin = tokio::task::spawn_blocking(move || {
                let (meta, cover) = load_audio(&audio_path)?;
                let protocol = cover.map(|img| picker_builtin.new_resize_protocol(img));
                Ok::<_, anyhow::Error>((meta, protocol))
            })
            .await;
            if let Ok(Ok((meta, protocol))) = builtin {
                return PreviewContent::Audio {
                    protocol,
                    meta,
                    hint: None,
                };
            }

            // Formats the built-in reader does not know, such as WMA.
            let has_ffprobe = executable_on_path("ffprobe");
            let has_ffmpeg = executable_on_path("ffmpeg");
            let meta = if has_ffprobe {
                probe_audio_metadata(&path).await.unwrap_or_default()
            } else {
                AudioMeta::default()
            };
            let protocol = if has_ffmpeg && meta.has_cover_art {
                match extract_audio_cover(&path).await {
                    Ok(cover_path) => tokio::task::spawn_blocking(move || {
                        let (img, _) = load_image(&cover_path)?;
                        Ok::<_, anyhow::Error>(picker.new_resize_protocol(img))
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok()),
                    Err(_) => None,
                }
            } else {
                None
            };
            let hint = if !has_ffprobe {
                Some("Install ffmpeg to preview this audio file".to_string())
            } else {
                None
            };
            PreviewContent::Audio {
                protocol,
                meta,
                hint,
            }
        }
        FileKind::Pdf => {
            let mut render_error = None;
            let (protocol, page_count) = match render_pdf_page_image(&path).await {
                Ok(pdf) => {
                    let protocol = tokio::task::spawn_blocking(move || {
                        let (img, _) = load_image(&pdf.image_path)?;
                        Ok::<_, anyhow::Error>(picker.new_resize_protocol(img))
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    (protocol, pdf.page_count)
                }
                Err(err) => {
                    render_error = Some(err);
                    (None, probe_pdf_pages(&path).await)
                }
            };

            let text_fallback = if protocol.is_none() && executable_on_path("pdftotext") {
                extract_pdf_text(&path)
                    .await
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            };

            let hint = if protocol.is_none() && text_fallback.is_none() {
                Some(match render_error {
                    Some(err) => format!("PDF preview failed: {err}"),
                    None => "PDF preview failed".to_string(),
                })
            } else {
                None
            };

            PreviewContent::Pdf {
                protocol,
                page_count,
                text_fallback,
                hint,
            }
        }
        FileKind::Binary => metadata_fallback(path).await,
    }
}

async fn generate_remote_preview(
    req: &PreviewRequest,
    session: &Arc<SshSession>,
    picker: Picker,
    preview_cfg: PreviewConfig,
    ui_theme: ThemeConfig,
    syntax_colors: SyntaxColorConfig,
) -> PreviewContent {
    let remote_path = req.path.clone();

    match req.kind {
        FileKind::Directory => {
            match session
                .list_entries(&remote_path, req.show_hidden, req.sort_mode)
                .await
            {
                Ok(mut entries) => {
                    entries.truncate(DIR_PREVIEW_LIMIT);
                    PreviewContent::Directory(entries)
                }
                Err(e) => PreviewContent::Error(format!("{e:#}")),
            }
        }
        FileKind::Text => match session
            .read_prefix(&remote_path, preview_cfg.max_bytes)
            .await
        {
            Ok((bytes, truncated)) => {
                let path_for_syntax = remote_path.clone();
                match tokio::task::spawn_blocking(move || {
                    load_text_preview_from_bytes(
                        &path_for_syntax,
                        bytes,
                        truncated,
                        &preview_cfg,
                        &ui_theme,
                        &syntax_colors,
                    )
                })
                .await
                {
                    Ok(Ok(TextPreviewOutcome::Text(tp))) => PreviewContent::Text(tp),
                    Ok(Ok(TextPreviewOutcome::Binary)) => {
                        remote_metadata_fallback(session, &remote_path).await
                    }
                    Ok(Err(e)) => PreviewContent::Error(format!("{e}")),
                    Err(e) => PreviewContent::Error(format!("preview task failed: {e}")),
                }
            }
            Err(e) => PreviewContent::Error(format!("{e:#}")),
        },
        FileKind::Binary => remote_metadata_fallback(session, &remote_path).await,
        FileKind::Video => {
            if req.size <= req.remote_max_preview_bytes && req.remote_max_preview_bytes > 0 {
                match session
                    .fetch_to_cache(&remote_path, req.size, req.modified)
                    .await
                {
                    Ok(cached) => {
                        let local_req = PreviewRequest {
                            path: cached,
                            remote: None,
                            ..req.clone()
                        };
                        return Box::pin(generate_preview(
                            &local_req,
                            picker,
                            preview_cfg,
                            ui_theme,
                            syntax_colors,
                        ))
                        .await;
                    }
                    Err(e) => return PreviewContent::Error(format!("SSH download failed: {e}")),
                }
            }
            PreviewContent::Video {
                protocol: None,
                meta: VideoMeta::default(),
                hint: Some(format!(
                    "Remote video ({}) exceeds {} preview cap — press P to stream live or Enter to download & open",
                    format_size(req.size),
                    format_size(req.remote_max_preview_bytes)
                )),
            }
        }
        FileKind::Image | FileKind::Archive | FileKind::Audio | FileKind::Pdf => {
            if req.size > req.remote_max_preview_bytes {
                let mut content = remote_metadata_fallback(session, &remote_path).await;
                if let PreviewContent::Metadata(ref mut meta) = content {
                    meta.size = format!(
                        "{} (exceeds {} remote preview cap — Enter to open)",
                        meta.size,
                        format_size(req.remote_max_preview_bytes)
                    );
                }
                return content;
            }
            match session
                .fetch_to_cache(&remote_path, req.size, req.modified)
                .await
            {
                Ok(cached) => {
                    let local_req = PreviewRequest {
                        path: cached,
                        remote: None,
                        ..req.clone()
                    };
                    Box::pin(generate_preview(
                        &local_req,
                        picker,
                        preview_cfg,
                        ui_theme,
                        syntax_colors,
                    ))
                    .await
                }
                Err(e) => PreviewContent::Error(format!("SSH download failed: {e}")),
            }
        }
    }
}

async fn remote_metadata_fallback(session: &Arc<SshSession>, path: &Path) -> PreviewContent {
    match session.stat_entry(path).await {
        Ok(entry) => PreviewContent::Metadata(FileMetaSummary::from_entry(&entry)),
        Err(e) => PreviewContent::Error(format!("{e}")),
    }
}

async fn metadata_fallback(path: PathBuf) -> PreviewContent {
    match tokio::task::spawn_blocking(move || FileEntry::from_path(path)).await {
        Ok(Ok(entry)) => PreviewContent::Metadata(FileMetaSummary::from_entry(&entry)),
        Ok(Err(e)) => PreviewContent::Error(format!("{e}")),
        Err(e) => PreviewContent::Error(format!("metadata task failed: {e}")),
    }
}
