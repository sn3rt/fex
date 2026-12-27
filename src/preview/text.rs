use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color as SyntectColor, FontStyle, ScopeSelectors, StyleModifier, Theme, ThemeItem, ThemeSet,
    ThemeSettings,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use crate::config::{PreviewConfig, SyntaxColorConfig, ThemeColorRef, ThemeConfig};

const BINARY_SNIFF_BYTES: usize = 8 * 1024;

pub(crate) struct SyntaxResources {
    pub(crate) syntax_set: SyntaxSet,
    pub(crate) default_themes: ThemeSet,
    pub(crate) extra_themes: two_face::theme::EmbeddedLazyThemeSet,
}

pub(crate) fn syntax_resources() -> &'static SyntaxResources {
    static RES: OnceLock<SyntaxResources> = OnceLock::new();
    RES.get_or_init(|| SyntaxResources {
        syntax_set: two_face::syntax::extra_newlines(),
        default_themes: ThemeSet::load_defaults(),
        extra_themes: two_face::theme::extra(),
    })
}

pub(crate) fn find_syntax_for_file<'a>(
    res: &'a SyntaxResources,
    path: Option<&Path>,
    first_line: Option<&str>,
) -> &'a SyntaxReference {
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

fn normalize_theme_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn ratatui_to_syntect_color(color: Color) -> SyntectColor {
    let (r, g, b) = match color {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Black => (24, 24, 37),
        Color::Red => (210, 80, 90),
        Color::Green => (130, 195, 130),
        Color::Yellow => (230, 200, 120),
        Color::Blue => (110, 160, 240),
        Color::Magenta => (200, 150, 240),
        Color::Cyan => (120, 210, 225),
        Color::Gray => (166, 173, 200),
        Color::DarkGray => (108, 112, 134),
        Color::LightRed => (243, 139, 168),
        Color::LightGreen => (166, 227, 161),
        Color::LightYellow => (249, 226, 175),
        Color::LightBlue => (137, 180, 250),
        Color::LightMagenta => (245, 194, 231),
        Color::LightCyan => (148, 226, 213),
        Color::White | Color::Reset | Color::Indexed(_) => (205, 214, 244),
    };
    SyntectColor { r, g, b, a: 255 }
}

fn scope_rule(selector: &str, color: Color, style: Option<FontStyle>) -> Option<ThemeItem> {
    let scope = ScopeSelectors::from_str(selector).ok()?;
    Some(ThemeItem {
        scope,
        style: StyleModifier {
            foreground: Some(ratatui_to_syntect_color(color)),
            background: None,
            font_style: style,
        },
    })
}

fn resolve_opt_color(opt: Option<ThemeColorRef>, ui_theme: &ThemeConfig, fallback: Color) -> Color {
    opt.map(|r| r.resolve(ui_theme)).unwrap_or(fallback)
}

fn build_fex_theme(ui_theme: &ThemeConfig, syntax: &SyntaxColorConfig) -> Theme {
    let fg = resolve_opt_color(syntax.fg, ui_theme, ui_theme.fg);
    let comment = resolve_opt_color(syntax.comment, ui_theme, ui_theme.muted);
    let keyword = resolve_opt_color(syntax.keyword, ui_theme, ui_theme.image);
    let string = resolve_opt_color(syntax.string, ui_theme, ui_theme.executable);
    let number = resolve_opt_color(syntax.number, ui_theme, ui_theme.pdf);
    let constant = resolve_opt_color(syntax.constant, ui_theme, ui_theme.pdf);
    let func = resolve_opt_color(syntax.func, ui_theme, ui_theme.dir);
    let type_name = resolve_opt_color(syntax.type_name, ui_theme, ui_theme.archive);
    let variable = resolve_opt_color(syntax.variable, ui_theme, fg);
    let operator = resolve_opt_color(syntax.operator, ui_theme, ui_theme.accent);
    let property = resolve_opt_color(syntax.property, ui_theme, ui_theme.audio);
    let macro_name = resolve_opt_color(syntax.macro_name, ui_theme, ui_theme.error);
    let punctuation = resolve_opt_color(syntax.punctuation, ui_theme, ui_theme.muted);

    let rules = [
        ("comment, punctuation.definition.comment", comment, Some(FontStyle::ITALIC)),
        ("keyword, storage.type, storage.modifier", keyword, Some(FontStyle::BOLD)),
        ("string, punctuation.definition.string", string, None),
        ("constant.numeric", number, None),
        ("constant, constant.language, constant.character.escape", constant, None),
        ("entity.name.function, support.function, variable.function", func, None),
        (
            "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, entity.name.trait, support.type, support.class",
            type_name,
            None,
        ),
        ("variable, variable.parameter", variable, None),
        ("keyword.operator, punctuation.accessor", operator, None),
        (
            "variable.other.member, variable.other.property, support.type.property-name, meta.object-literal.key, entity.name.tag",
            property,
            None,
        ),
        ("support.macro, entity.name.macro, meta.annotation, entity.other.attribute-name", macro_name, None),
        ("punctuation", punctuation, None),
    ];

    let scopes = rules
        .into_iter()
        .filter_map(|(sel, col, fs)| scope_rule(sel, col, fs))
        .collect();

    Theme {
        name: Some("fex".to_string()),
        author: Some("fex".to_string()),
        settings: ThemeSettings {
            foreground: Some(ratatui_to_syntect_color(fg)),
            background: ui_theme.bg.map(ratatui_to_syntect_color),
            ..ThemeSettings::default()
        },
        scopes,
    }
}

/// Resolves the active `syntect` syntax theme from `theme_name`, `ui_theme`, and
/// any per-token `fex.syntax` overrides.
pub(crate) fn resolve_syntax_theme(
    theme_name: &str,
    ui_theme: &ThemeConfig,
    syntax: &SyntaxColorConfig,
) -> Theme {
    let trimmed = theme_name.trim();
    if trimmed.eq_ignore_ascii_case("fex") || trimmed.eq_ignore_ascii_case("auto") {
        return build_fex_theme(ui_theme, syntax);
    }

    let res = syntax_resources();
    let needle = normalize_theme_key(trimmed);

    let mut base = res
        .default_themes
        .themes
        .get(trimmed)
        .cloned()
        .or_else(|| {
            two_face::theme::EmbeddedLazyThemeSet::theme_names()
                .iter()
                .find(|t| normalize_theme_key(t.as_name()) == needle)
                .map(|t| res.extra_themes.get(*t).clone())
        })
        .or_else(|| {
            res.default_themes
                .themes
                .iter()
                .find(|(name, _)| normalize_theme_key(name) == needle)
                .map(|(_, t)| t.clone())
        })
        .or_else(|| res.default_themes.themes.get("base16-ocean.dark").cloned())
        .or_else(|| res.default_themes.themes.values().next().cloned())
        .unwrap_or_else(|| build_fex_theme(ui_theme, syntax));

    // Apply any explicit `fex.syntax` overrides on top of the selected base theme.
    if !syntax.is_empty() {
        if let Some(fg) = syntax.fg {
            base.settings.foreground = Some(ratatui_to_syntect_color(fg.resolve(ui_theme)));
        }
        let overrides: [(&str, Option<ThemeColorRef>, Option<FontStyle>); 12] = [
            ("comment, punctuation.definition.comment", syntax.comment, Some(FontStyle::ITALIC)),
            ("keyword, storage.type, storage.modifier", syntax.keyword, None),
            ("string, punctuation.definition.string", syntax.string, None),
            ("constant.numeric", syntax.number, None),
            ("constant, constant.language", syntax.constant, None),
            ("entity.name.function, support.function, variable.function", syntax.func, None),
            (
                "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, support.type",
                syntax.type_name,
                None,
            ),
            ("variable, variable.parameter", syntax.variable, None),
            ("keyword.operator, punctuation.accessor", syntax.operator, None),
            (
                "variable.other.member, variable.other.property, support.type.property-name, entity.name.tag",
                syntax.property,
                None,
            ),
            ("support.macro, entity.name.macro, meta.annotation, entity.other.attribute-name", syntax.macro_name, None),
            ("punctuation", syntax.punctuation, None),
        ];
        for (sel, opt_col, fs) in overrides {
            if let Some(c) = opt_col
                && let Some(item) = scope_rule(sel, c.resolve(ui_theme), fs)
            {
                base.scopes.push(item);
            }
        }
    }

    base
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

pub fn load_text_preview(
    path: &Path,
    cfg: &PreviewConfig,
    ui_theme: &ThemeConfig,
    syntax_colors: &SyntaxColorConfig,
) -> Result<TextPreviewOutcome> {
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

    load_text_preview_from_bytes(path, buf, truncated, cfg, ui_theme, syntax_colors)
}

pub fn load_text_preview_from_bytes(
    path: &Path,
    mut buf: Vec<u8>,
    mut truncated: bool,
    cfg: &PreviewConfig,
    ui_theme: &ThemeConfig,
    syntax_colors: &SyntaxColorConfig,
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
    let theme = resolve_syntax_theme(&cfg.syntax_theme, ui_theme, syntax_colors);

    let mut highlighter = HighlightLines::new(syntax, &theme);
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
    fn highlights_rust_toml_nix_and_typescript_via_two_face() {
        let dir = TempDir::new().unwrap();
        let cfg = PreviewConfig::default();
        let theme = ThemeConfig::default();
        let syntax = SyntaxColorConfig::default();

        for (fname, body, expected_contains) in [
            ("sample.rs", "fn main() { println!(\"hi\"); }\n", "Rust"),
            ("Cargo.toml", "[package]\nname = \"fex\"\n", "TOML"),
            ("flake.nix", "{ inputs, ... }: { x = 1; }\n", "Nix"),
            ("app.ts", "const x: number = 42;\n", "TypeScript"),
        ] {
            let file = dir.path().join(fname);
            fs::write(&file, body).unwrap();
            match load_text_preview(&file, &cfg, &theme, &syntax).unwrap() {
                TextPreviewOutcome::Text(preview) => {
                    assert!(
                        preview.syntax_name.contains(expected_contains),
                        "expected {fname} syntax to contain {expected_contains}, got {}",
                        preview.syntax_name
                    );
                }
                TextPreviewOutcome::Binary => panic!("expected text preview for {fname}"),
            }
        }
    }

    #[test]
    fn builds_custom_fex_syntax_theme_from_theme_and_overrides() {
        let ui_theme = ThemeConfig::default();
        let syntax = SyntaxColorConfig {
            keyword: Some(ThemeColorRef::Fixed(Color::Rgb(0x11, 0x22, 0x33))),
            ..Default::default()
        };
        let resolved = resolve_syntax_theme("fex", &ui_theme, &syntax);
        assert_eq!(resolved.name.as_deref(), Some("fex"));
        assert!(!resolved.scopes.is_empty());

        let nord = resolve_syntax_theme("nord", &ui_theme, &syntax);
        assert!(nord.scopes.len() > 1);
    }

    #[test]
    fn detects_binary_null_bytes() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("blob.dat");
        fs::write(&file, b"ELF\x00\x01\x02\x03binary").unwrap();

        assert!(matches!(
            load_text_preview(
                &file,
                &PreviewConfig::default(),
                &ThemeConfig::default(),
                &SyntaxColorConfig::default()
            )
            .unwrap(),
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
        match load_text_preview(
            &file,
            &cfg,
            &ThemeConfig::default(),
            &SyntaxColorConfig::default(),
        )
        .unwrap()
        {
            TextPreviewOutcome::Text(preview) => {
                assert_eq!(preview.line_count, cfg.max_lines);
                assert!(preview.truncated);
            }
            TextPreviewOutcome::Binary => panic!("expected text preview"),
        }
    }
}
