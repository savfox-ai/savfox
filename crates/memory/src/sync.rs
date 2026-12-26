use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tracing::info;
use walkdir::WalkDir;

use crate::types::{MemoryChunk, MemoryMetadata, MemorySource};

pub struct MemoryFileSync {
    memory_dir: PathBuf,
    chunk_tokens: usize,
    chunk_overlap: usize,
}

impl MemoryFileSync {
    #[must_use]
    pub fn new(memory_dir: PathBuf, chunk_tokens: usize, chunk_overlap: usize) -> Self {
        Self {
            memory_dir,
            chunk_tokens,
            chunk_overlap,
        }
    }

    pub fn scan_memory_files(&self) -> Result<Vec<MemoryFileEntry>, std::io::Error> {
        let mut entries = Vec::new();

        if !self.memory_dir.try_exists()? {
            return Ok(entries);
        }

        for entry in WalkDir::new(&self.memory_dir)
            .follow_links(true)
            .into_iter()
        {
            let entry = entry.map_err(std::io::Error::other)?;
            let path = entry.path();

            if path.is_file()
                && let Some(ext) = path.extension()
                && (ext == "md" || ext == "qmd" || ext == "txt")
            {
                let content = std::fs::read_to_string(path)?;
                let hash = Self::hash_content(&content);
                entries.push(MemoryFileEntry {
                    path: path.to_path_buf(),
                    content,
                    hash,
                });
            }
        }

        info!("Scanned {} memory files", entries.len());
        Ok(entries)
    }

    #[must_use]
    pub fn chunk_file(&self, entry: &MemoryFileEntry) -> Vec<MemoryChunk> {
        let chunks = chunk_markdown(&entry.content, self.chunk_tokens, self.chunk_overlap);

        chunks
            .into_iter()
            .map(|chunk| MemoryChunk {
                id: uuid::Uuid::new_v4().to_string(),
                source: MemorySource::File,
                content: chunk.content,
                embedding: None,
                metadata: MemoryMetadata {
                    file_path: Some(entry.path.to_string_lossy().to_string()),
                    line_start: chunk.line_start,
                    line_end: chunk.line_end,
                    token_count: chunk.token_count,
                    hash: entry.hash.clone(),
                },
                created_at: arkret_canonical::Timestamp::now(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .collect()
    }

    pub fn compute_file_hash(path: &Path) -> Result<String, std::io::Error> {
        let content = std::fs::read_to_string(path)?;
        Ok(Self::hash_content(&content))
    }

    fn hash_content(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct MemoryFileEntry {
    pub path: PathBuf,
    pub content: String,
    pub hash: String,
}

#[derive(Debug, Clone)]
pub struct ChunkResult {
    pub content: String,
    pub line_start: usize,
    pub line_end: usize,
    pub token_count: usize,
}

/// Split on UTF-8 boundaries, preferring nearby headings and whole lines.
/// A zero budget produces no chunks. Overlap is bounded to guarantee progress.
#[must_use]
pub fn chunk_markdown(mut content: &str, max_tokens: usize, overlap: usize) -> Vec<ChunkResult> {
    if max_tokens == 0 {
        return Vec::new();
    }
    // At most 4N characters also fit the word bound in estimate_tokens:
    // consecutive words require at least one separating whitespace character.
    let max_chars = max_tokens.saturating_mul(4);
    let overlap_chars = overlap.min(max_tokens / 2).saturating_mul(4);
    let mut chunks = Vec::new();
    let mut line_start = 1;
    while !content.is_empty() {
        let mut end = content.len();
        let mut line_break = None;
        for (count, (offset, ch)) in content.char_indices().enumerate() {
            if count == max_chars {
                end = line_break.unwrap_or(offset);
                break;
            }
            if ch == '\n' && count >= max_chars / 2 {
                let next = offset + 1;
                let heading = content[next..].trim_start_matches('#');
                let hashes = content.len() - next - heading.len();
                if (1..=6).contains(&hashes) && heading.starts_with(char::is_whitespace) {
                    end = next;
                    break;
                }
                line_break = Some(next);
            }
        }
        let text = &content[..end];
        let newlines = text.matches('\n').count();
        chunks.push(ChunkResult {
            content: text.to_owned(),
            line_start,
            line_end: line_start + newlines - usize::from(text.ends_with('\n')),
            token_count: estimate_tokens(text),
        });
        if end == content.len() {
            break;
        }
        let keep = overlap_chars.min(text.chars().count() / 2);
        let advance = text
            .char_indices()
            .rev()
            .nth(keep)
            .map_or(end, |(i, c)| i + c.len_utf8());
        line_start += text[..advance].matches('\n').count();
        content = &content[advance..];
    }
    chunks
}

#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    let char_count = text.chars().count();
    let word_count = text.split_whitespace().count();

    (char_count / 4).max(word_count / 2).max(1)
}

pub struct SessionFileSync {
    sessions_dir: PathBuf,
}

impl SessionFileSync {
    #[must_use]
    pub fn new(sessions_dir: PathBuf) -> Self {
        Self { sessions_dir }
    }

    pub fn scan_session_files(&self) -> Result<Vec<SessionFileEntry>, std::io::Error> {
        let mut entries = Vec::new();

        if !self.sessions_dir.try_exists()? {
            return Ok(entries);
        }

        for entry in WalkDir::new(&self.sessions_dir)
            .follow_links(true)
            .into_iter()
        {
            let entry = entry.map_err(std::io::Error::other)?;
            let path = entry.path();

            if path.is_file()
                && let Some(ext) = path.extension()
                && (ext == "json" || ext == "md")
            {
                let content = std::fs::read_to_string(path)?;
                let hash = MemoryFileSync::hash_content(&content);
                entries.push(SessionFileEntry {
                    path: path.to_path_buf(),
                    content,
                    hash,
                    session_id: extract_session_id(path),
                });
            }
        }

        Ok(entries)
    }

    #[must_use]
    pub fn build_session_chunks(
        &self,
        entry: &SessionFileEntry,
        chunk_tokens: usize,
        overlap: usize,
    ) -> Vec<MemoryChunk> {
        let chunks = chunk_markdown(&entry.content, chunk_tokens, overlap);

        chunks
            .into_iter()
            .map(|chunk| MemoryChunk {
                id: uuid::Uuid::new_v4().to_string(),
                source: MemorySource::Session,
                content: chunk.content,
                embedding: None,
                metadata: MemoryMetadata {
                    file_path: Some(entry.path.to_string_lossy().to_string()),
                    line_start: chunk.line_start,
                    line_end: chunk.line_end,
                    token_count: chunk.token_count,
                    hash: entry.hash.clone(),
                },
                created_at: arkret_canonical::Timestamp::now(),
                updated_at: arkret_canonical::Timestamp::now(),
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct SessionFileEntry {
    pub path: PathBuf,
    pub content: String,
    pub hash: String,
    pub session_id: Option<String>,
}

fn extract_session_id(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_owned())
}

#[cfg(test)]
mod chunk_tests {
    use super::*;

    #[test]
    fn chunks_are_bounded_and_lossless_without_overlap() {
        let data = format!(
            "# title\n{}\n```\n{}\n```\n",
            "中文".repeat(150),
            "a b ".repeat(200)
        );
        assert!(chunk_markdown(&data, 0, 0).is_empty());
        for budget in [1, 5, 32, usize::MAX] {
            for overlap in [0, 2, usize::MAX] {
                let chunks = chunk_markdown(&data, budget, overlap);
                assert!(chunks.len() <= data.chars().count());
                for chunk in &chunks {
                    assert!(!chunk.content.is_empty());
                    assert_eq!(chunk.token_count, estimate_tokens(&chunk.content));
                    assert!(chunk.token_count <= budget);
                    assert!(chunk.line_start <= chunk.line_end && chunk.line_end <= 5);
                }
                if overlap == 0 {
                    assert_eq!(
                        chunks
                            .into_iter()
                            .map(|chunk| chunk.content)
                            .collect::<String>(),
                        data
                    );
                }
            }
        }
    }
}
