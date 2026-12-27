use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, ThemeSet};
use syntect::parsing::SyntaxSet;

use crate::config::PreviewConfig;

const BINARY_SNIFF_BYTES: usize = 8 * 1024;

pub(crate) struct SyntaxResources {
    pub(crate) syntax_set: SyntaxSet,
    pub(crate) theme_set: ThemeSet,
}

pub(crate) fn syntax_resources() -> &'static SyntaxResources {
    static RES: OnceLock<SyntaxResources> = OnceLock::new();
    RES.get_or_init(|| SyntaxResources {
        syntax_set: SyntaxSet::load_defaults_newlines(),
        theme_set: ThemeSet::load_defaults(),
    })
}

pub(crate) fn find_syntax_for_file<'a>(
    res: &'a SyntaxResources,
    path: Option<&Path>,
    first_line: Option<&str>,
) -> &'a syntect::parsing::SyntaxReference {
    path.and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .and_then(|ext| res.syntax_set.find_syntax_by_extension(ext))
        .or_else(|| {
            path.and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .and_then(|name| res.syntax_set.find_syntax_by_token(name))
        })
        .or_else(|| first_line.and_then(|first| res.syntax_set.find_syntax_by_first_line(first)))
        .unwrap_or_else(|| res.syntax_set.find_syntax_plain_text())
}

#[derive(Debug, Clone)]
pub struct TextPreview {
    pub text: Text<'static>,
    pub syntax_name: String,
    pub line_count: usize,
    pub truncated: bool,
}

#[derive(Debug)]
pub enum TextPreviewOutcome {
    Text(TextPreview),
    Binary,
}

pub fn load_text_preview(path: &Path, cfg: &PreviewConfig) -> Result<TextPreviewOutcome> {
    let mut file =
        File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut buf = Vec::with_capacity(16 * 1024);
    file.by_ref()
        .take((cfg.max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", path.display()))?;

    let mut truncated = false;
    if buf.len() > cfg.max_bytes {
        buf.truncate(cfg.max_bytes);
        truncated = true;
    }

    load_text_preview_from_bytes(path, buf, truncated, cfg)
}

pub fn load_text_preview_from_bytes(
    path: &Path,
    mut buf: Vec<u8>,
    mut truncated: bool,
    cfg: &PreviewConfig,
) -> Result<TextPreviewOutcome> {
    if buf.len() > cfg.max_bytes {
        buf.truncate(cfg.max_bytes);
        truncated = true;
    }

    let sniff_len = buf.len().min(BINARY_SNIFF_BYTES);
    if buf[..sniff_len].contains(&0) {
        return Ok(TextPreviewOutcome::Binary);
    }

    let content = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(err) => {
            let bytes = err.into_bytes();
            let lossy = String::from_utf8_lossy(&bytes);
            // If a large portion of characters are invalid UTF-8, treat as binary.
            let total_chars = lossy.chars().count().max(1);
            let bad_chars = lossy.chars().filter(|&c| c == '\u{FFFD}').count();
            if bad_chars * 10 > total_chars {
                return Ok(TextPreviewOutcome::Binary);
            }
            lossy.into_owned()
        }
    };

    let res = syntax_resources();
    let syntax = find_syntax_for_file(res, Some(path), content.lines().next());

    let theme = res
        .theme_set
        .themes
        .get(&cfg.syntax_theme)
        .or_else(|| res.theme_set.themes.get("base16-ocean.dark"))
        .or_else(|| res.theme_set.themes.values().next())
        .context("no syntect theme available")?;

    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut lines: Vec<Line<'static>> = Vec::new();

    for (idx, raw_line) in content.split_inclusive('\n').enumerate() {
        if idx >= cfg.max_lines {
            truncated = true;
            break;
        }
        let highlighted = highlighter
            .highlight_line(raw_line, &res.syntax_set)
            .unwrap_or_default();

        let spans: Vec<Span<'static>> = highlighted
            .into_iter()
            .map(|(style, segment)| {
                let cleaned = segment.trim_end_matches(['\r', '\n']).replace('\t', "    ");
                let mut ratatui_style = Style::default().fg(Color::Rgb(
                    style.foreground.r,
                    style.foreground.g,
                    style.foreground.b,
                ));
                if style.font_style.contains(FontStyle::BOLD) {
                    ratatui_style = ratatui_style.add_modifier(Modifier::BOLD);
                }
                if style.font_style.contains(FontStyle::ITALIC) {
                    ratatui_style = ratatui_style.add_modifier(Modifier::ITALIC);
                }
                if style.font_style.contains(FontStyle::UNDERLINE) {
                    ratatui_style = ratatui_style.add_modifier(Modifier::UNDERLINED);
                }
                Span::styled(cleaned, ratatui_style)
            })
            .collect();

        lines.push(Line::from(spans));
    }

    let line_count = lines.len();
    Ok(TextPreviewOutcome::Text(TextPreview {
        text: Text::from(lines),
        syntax_name: syntax.name.clone(),
        line_count,
        truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn highlights_rust_source() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("sample.rs");
        fs::write(&file, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

        let cfg = PreviewConfig::default();
        match load_text_preview(&file, &cfg).unwrap() {
            TextPreviewOutcome::Text(preview) => {
                assert_eq!(preview.syntax_name, "Rust");
                assert_eq!(preview.line_count, 3);
                assert!(!preview.truncated);
            }
            TextPreviewOutcome::Binary => panic!("expected text preview"),
        }
    }

    #[test]
    fn detects_binary_null_bytes() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("blob.dat");
        fs::write(&file, b"ELF\x00\x01\x02\x03binary").unwrap();

        assert!(matches!(
            load_text_preview(&file, &PreviewConfig::default()).unwrap(),
            TextPreviewOutcome::Binary
        ));
    }

    #[test]
    fn truncates_long_files() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("long.txt");
        let content: String = (0..400).map(|i| format!("line {i}\n")).collect();
        fs::write(&file, content).unwrap();

        let cfg = PreviewConfig::default();
        match load_text_preview(&file, &cfg).unwrap() {
            TextPreviewOutcome::Text(preview) => {
                assert_eq!(preview.line_count, cfg.max_lines);
                assert!(preview.truncated);
            }
            TextPreviewOutcome::Binary => panic!("expected text preview"),
        }
    }
}
