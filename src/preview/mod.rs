pub mod media;
pub mod text;

use std::path::PathBuf;
use std::time::Duration;

use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::PreviewConfig;
use crate::fs_entry::{
    FileEntry, FileKind, SortMode, format_permissions, format_size, format_time, read_dir_entries,
};
use crate::preview::media::{
    ImageMeta, VideoMeta, extract_video_thumbnail, load_image, probe_video_metadata,
};
use crate::preview::text::{TextPreview, TextPreviewOutcome, load_text_preview};

const DIR_PREVIEW_LIMIT: usize = 200;

#[derive(Debug, Clone)]
pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
    pub kind: FileKind,
    pub show_hidden: bool,
    pub sort_mode: SortMode,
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
    Image {
        protocol: StatefulProtocol,
        meta: ImageMeta,
    },
    Video {
        protocol: Option<StatefulProtocol>,
        meta: VideoMeta,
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
    preview_cfg: PreviewConfig,
) -> (
    mpsc::UnboundedSender<PreviewRequest>,
    mpsc::UnboundedReceiver<PreviewResult>,
) {
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<PreviewRequest>();
    let (res_tx, res_rx) = mpsc::unbounded_channel::<PreviewResult>();

    tokio::spawn(async move {
        let mut active_task: Option<JoinHandle<()>> = None;

        while let Some(req) = req_rx.recv().await {
            // Drain any queued older requests so we only process the latest cursor target.
            let mut latest = req;
            while let Ok(newer) = req_rx.try_recv() {
                latest = newer;
            }

            if let Some(handle) = active_task.take() {
                handle.abort();
            }

            let picker_clone = picker.clone();
            let cfg_clone = preview_cfg.clone();
            let res_tx_clone = res_tx.clone();

            active_task = Some(tokio::spawn(async move {
                if matches!(latest.kind, FileKind::Image | FileKind::Video)
                    && cfg_clone.debounce_ms > 0
                {
                    tokio::time::sleep(Duration::from_millis(cfg_clone.debounce_ms)).await;
                }

                let content = generate_preview(&latest, picker_clone, cfg_clone).await;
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
) -> PreviewContent {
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
            match tokio::task::spawn_blocking(move || load_text_preview(&path, &preview_cfg)).await
            {
                Ok(Ok(TextPreviewOutcome::Text(tp))) => PreviewContent::Text(tp),
                Ok(Ok(TextPreviewOutcome::Binary)) => metadata_fallback(path_for_meta).await,
                Ok(Err(e)) => PreviewContent::Error(format!("{e}")),
                Err(e) => PreviewContent::Error(format!("preview task failed: {e}")),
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
            let meta = probe_video_metadata(&path).await.unwrap_or_default();
            let protocol = match extract_video_thumbnail(&path, meta.duration_secs).await {
                Ok(thumb_path) => tokio::task::spawn_blocking(move || {
                    let (img, _) = load_image(&thumb_path)?;
                    Ok::<_, anyhow::Error>(picker.new_resize_protocol(img))
                })
                .await
                .ok()
                .and_then(|r| r.ok()),
                Err(_) => None,
            };
            PreviewContent::Video { protocol, meta }
        }
        FileKind::Audio | FileKind::Archive | FileKind::Binary => metadata_fallback(path).await,
    }
}

async fn metadata_fallback(path: PathBuf) -> PreviewContent {
    match tokio::task::spawn_blocking(move || FileEntry::from_path(path)).await {
        Ok(Ok(entry)) => PreviewContent::Metadata(FileMetaSummary::from_entry(&entry)),
        Ok(Err(e)) => PreviewContent::Error(format!("{e}")),
        Err(e) => PreviewContent::Error(format!("metadata task failed: {e}")),
    }
}
