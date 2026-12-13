use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Parses pasted/dropped terminal text into existing local filesystem paths.
/// Supports:
/// - `file:///abs/path` and `file://localhost/abs/path` URIs (with `%XX` decoding)
/// - Single-quoted (`'/path/with spaces'`) and double-quoted (`"/path/with spaces"`) paths
/// - Backslash-escaped spaces (`/path/with\ spaces`)
/// - Newline- or whitespace-separated multiple dropped paths
pub fn parse_dropped_paths(raw: &str) -> Vec<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    // First try line-based parsing if every non-empty line looks like a file:// URI
    // or a direct existing path (common when dragging unquoted paths with spaces).
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    if !lines.is_empty() {
        let mut all_lines_valid = true;
        let mut line_paths = Vec::with_capacity(lines.len());
        for line in &lines {
            if let Some(p) = resolve_candidate_path(line) {
                line_paths.push(p);
            } else {
                all_lines_valid = false;
                break;
            }
        }
        if all_lines_valid {
            for p in line_paths {
                if seen.insert(p.clone()) {
                    results.push(p);
                }
            }
            return results;
        }
    }

    // Fall back to shell-style tokenization (Kitty/WezTerm/Ghostty/Foot drop format).
    for token in split_shell_tokens(trimmed) {
        if let Some(p) = resolve_candidate_path(&token)
            && seen.insert(p.clone())
        {
            results.push(p);
        }
    }

    results
}

fn resolve_candidate_path(token: &str) -> Option<PathBuf> {
    let cleaned = token.trim();
    if cleaned.is_empty() {
        return None;
    }

    let path = if let Some(rest) = cleaned.strip_prefix("file://") {
        let stripped_host = rest.strip_prefix("localhost").unwrap_or(rest);
        if !stripped_host.starts_with('/') {
            return None;
        }
        let decoded = percent_decode(stripped_host)?;
        PathBuf::from(decoded)
    } else if let Some(rest) = cleaned.strip_prefix("~/") {
        let home = std::env::var("HOME").ok()?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(cleaned)
    };

    if path.exists() || fs::symlink_metadata(&path).is_ok() {
        Some(path)
    } else {
        None
    }
}

fn split_shell_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }

        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => current.push(ch),
            }
            continue;
        }

        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => escaped = true,
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Encodes local filesystem paths as an RFC 2483 `text/uri-list` payload (`file:///...\r\n`)
/// suitable for Wayland (`wl-copy --type text/uri-list`) and X11 (`xclip -t text/uri-list`).
pub fn paths_to_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in paths {
        let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        out.push_str("file://");
        out.push_str(&percent_encode_path(&abs));
        out.push_str("\r\n");
    }
    out
}

fn percent_encode_path(path: &Path) -> String {
    let raw = path.as_os_str().as_encoded_bytes();
    let mut out = String::with_capacity(raw.len() + 8);
    for &b in raw {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_shell_quoted_escaped_and_file_uri_drops() {
        let dir = TempDir::new().unwrap();
        let spaced = dir.path().join("my photo #1.png");
        let plain = dir.path().join("notes.txt");
        let utf8 = dir.path().join("café.md");
        fs::write(&spaced, "png").unwrap();
        fs::write(&plain, "txt").unwrap();
        fs::write(&utf8, "md").unwrap();

        // Single-quoted + plain space-separated drop (typical Kitty/Ghostty drop)
        let pasted_shell = format!("'{}' {}", spaced.display(), plain.display());
        let parsed = parse_dropped_paths(&pasted_shell);
        assert_eq!(parsed, vec![spaced.clone(), plain.clone()]);

        // Backslash-escaped spaces drop
        let escaped = spaced.display().to_string().replace(' ', "\\ ");
        assert_eq!(parse_dropped_paths(&escaped), vec![spaced.clone()]);

        // Percent-encoded file:// URI list (including # and UTF-8 bytes)
        let uri_list = paths_to_uri_list(&[spaced.clone(), utf8.clone()]);
        assert!(uri_list.contains("file://"));
        assert!(uri_list.contains("%20"));
        assert!(uri_list.contains("%23"));
        assert!(uri_list.ends_with("\r\n"));

        let decoded = parse_dropped_paths(&uri_list);
        assert_eq!(
            decoded,
            vec![
                fs::canonicalize(&spaced).unwrap(),
                fs::canonicalize(&utf8).unwrap()
            ]
        );
    }

    #[test]
    fn ignores_non_existent_pasted_text() {
        assert!(parse_dropped_paths("hello world not a file").is_empty());
        assert!(parse_dropped_paths("https://example.com/file.png").is_empty());
    }
}
