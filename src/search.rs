use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ignore::WalkBuilder;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use tokio::sync::mpsc;

use crate::fs_entry::FileEntry;

const MAX_FUZZY_CANDIDATES: usize = 50_000;
const FUZZY_BATCH_SIZE: usize = 256;

#[derive(Debug, Clone)]
pub struct FuzzyCandidate {
    pub path: PathBuf,
    pub display: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct FuzzyMatch {
    pub path: PathBuf,
    pub display: String,
    pub is_dir: bool,
    pub score: u32,
}

#[derive(Debug)]
pub struct FuzzyBatch {
    pub generation: u64,
    pub items: Vec<FuzzyCandidate>,
    pub done: bool,
}

pub fn filter_entries(entries: &[FileEntry], query: &str) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..entries.len()).collect();
    }

    let mut matcher = Matcher::new(MatcherConfig::DEFAULT.match_paths());
    let pattern = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();

    entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let hay = Utf32Str::new(&entry.name, &mut buf);
            pattern.score(hay, &mut matcher).map(|_| idx)
        })
        .collect()
}

pub fn score_candidates(
    candidates: &[FuzzyCandidate],
    query: &str,
    limit: usize,
) -> Vec<FuzzyMatch> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return candidates
            .iter()
            .take(limit)
            .map(|c| FuzzyMatch {
                path: c.path.clone(),
                display: c.display.clone(),
                is_dir: c.is_dir,
                score: 0,
            })
            .collect();
    }

    let mut matcher = Matcher::new(MatcherConfig::DEFAULT.match_paths());
    let pattern = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();

    let mut scored: Vec<FuzzyMatch> = candidates
        .iter()
        .filter_map(|c| {
            let hay = Utf32Str::new(&c.display, &mut buf);
            pattern.score(hay, &mut matcher).map(|score| FuzzyMatch {
                path: c.path.clone(),
                display: c.display.clone(),
                is_dir: c.is_dir,
                score,
            })
        })
        .collect();

    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.display.len().cmp(&b.display.len()))
            .then_with(|| a.display.cmp(&b.display))
    });
    scored.truncate(limit);
    scored
}

pub fn spawn_fuzzy_walk(
    generation: u64,
    root: PathBuf,
    show_hidden: bool,
    tx: mpsc::UnboundedSender<FuzzyBatch>,
) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);

    tokio::task::spawn_blocking(move || {
        let mut builder = WalkBuilder::new(&root);
        builder
            .hidden(!show_hidden)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|e| e.file_name() != ".git");

        let mut batch = Vec::with_capacity(FUZZY_BATCH_SIZE);
        let mut total = 0usize;

        for entry in builder.build().flatten() {
            if cancel_worker.load(Ordering::Relaxed) {
                return;
            }
            let path = entry.path();
            if path == root {
                continue;
            }
            let rel = path.strip_prefix(&root).unwrap_or(path);
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            let mut display = rel.to_string_lossy().into_owned();
            if is_dir {
                display.push('/');
            }

            batch.push(FuzzyCandidate {
                path: path.to_path_buf(),
                display,
                is_dir,
            });
            total += 1;

            if batch.len() >= FUZZY_BATCH_SIZE {
                let items = std::mem::replace(&mut batch, Vec::with_capacity(FUZZY_BATCH_SIZE));
                if tx
                    .send(FuzzyBatch {
                        generation,
                        items,
                        done: false,
                    })
                    .is_err()
                {
                    return;
                }
            }

            if total >= MAX_FUZZY_CANDIDATES {
                break;
            }
        }

        if !cancel_worker.load(Ordering::Relaxed) {
            let _ = tx.send(FuzzyBatch {
                generation,
                items: batch,
                done: true,
            });
        }
    });

    cancel
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_entry::{SortMode, read_dir_entries};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn filters_entries_with_fuzzy_matching() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("main.rs"), "").unwrap();
        fs::write(dir.path().join("readme.md"), "").unwrap();

        let entries = read_dir_entries(dir.path(), false, SortMode::Name).unwrap();
        let matched = filter_entries(&entries, "cgt");
        assert_eq!(matched.len(), 1);
        assert_eq!(entries[matched[0]].name, "Cargo.toml");

        assert_eq!(filter_entries(&entries, "").len(), 3);
    }

    #[test]
    fn ranks_fuzzy_candidates_by_match_quality() {
        let candidates = vec![
            FuzzyCandidate {
                path: PathBuf::from("a/very/long/src_main_helper.rs"),
                display: "a/very/long/src_main_helper.rs".to_string(),
                is_dir: false,
            },
            FuzzyCandidate {
                path: PathBuf::from("src/main.rs"),
                display: "src/main.rs".to_string(),
                is_dir: false,
            },
            FuzzyCandidate {
                path: PathBuf::from("docs/notes.md"),
                display: "docs/notes.md".to_string(),
                is_dir: false,
            },
        ];

        let hits = score_candidates(&candidates, "main.rs", 10);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].display, "src/main.rs");
    }
}
