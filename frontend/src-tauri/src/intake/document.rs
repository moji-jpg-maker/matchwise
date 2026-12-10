//! Document intake: a `.txt` or `.json` file staff send to the staff bot becomes one queue row per person.
//!
//! The file is checked for size and UTF-8, split by the same core parsers the desktop bulk intake uses, and written
//! as `document` rows with a stable source key (`doc:<file_unique_id>:<index>`). Re-uploading the same file adds
//! nothing; the same person in a different file is skipped by text hash. Nothing here is Tauri-specific.

use matchmaking_core::{parse_entries, parse_json_corpus, split_corpus, ParsedCorpus};
use sqlx::SqlitePool;

use super::repo;
use super::segment::{Bundle, SourceKind};

/// The largest document accepted. Telegram's bot download limit is 20 MB; this is deliberately much smaller.
pub const MAX_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;

/// The two document formats intake understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Txt,
    Json,
}

/// Why a document could not be turned into entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocError {
    TooLarge,
    NotUtf8,
    Invalid(String),
}

impl std::fmt::Display for DocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocError::TooLarge => write!(f, "the file is larger than 2 MB"),
            DocError::NotUtf8 => write!(f, "the file is not UTF-8 text"),
            DocError::Invalid(message) => write!(f, "{message}"),
        }
    }
}

/// What one uploaded file did to the queue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchReport {
    pub queued: usize,
    pub skipped: usize,
    pub dropped: usize,
    pub truncated: usize,
    /// The shared source-key prefix (`doc:<file_unique_id>:`) every row in this batch carries.
    pub prefix: String,
}

/// Decide whether a document is one we read. The extension wins, then the MIME type. Images are left to the photo
/// path (which returns `None` here so the caller refuses them as documents).
pub fn classify(file_name: Option<&str>, mime: Option<&str>) -> Option<DocKind> {
    if let Some(name) = file_name {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".txt") {
            return Some(DocKind::Txt);
        }
        if lower.ends_with(".json") {
            return Some(DocKind::Json);
        }
    }
    match mime {
        Some("text/plain") => Some(DocKind::Txt),
        Some("application/json") => Some(DocKind::Json),
        _ => None,
    }
}

/// Parse a document's bytes into entries. Refuses anything over the size limit or that is not UTF-8, and strips a
/// leading byte-order mark. A malformed JSON file is an error and adds nothing to the queue.
pub fn parse_document(kind: DocKind, bytes: &[u8]) -> Result<ParsedCorpus, DocError> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(DocError::TooLarge);
    }
    let mut text = String::from_utf8(bytes.to_vec()).map_err(|_| DocError::NotUtf8)?;
    if let Some(stripped) = text.strip_prefix('\u{feff}') {
        text = stripped.to_string();
    }
    match kind {
        DocKind::Txt => Ok(split_corpus(&text)),
        DocKind::Json => {
            let items = parse_json_corpus(&text).map_err(DocError::Invalid)?;
            Ok(parse_entries(&items))
        }
    }
}

/// Write every usable entry as a `document` row. A row rejected as a duplicate (its source key or text hash was seen
/// before) counts as skipped; an empty entry counts as dropped.
pub async fn enqueue_document(
    pool: &SqlitePool,
    chat_id: i64,
    uid: &str,
    msg_date: i64,
    parsed: ParsedCorpus,
) -> Result<BatchReport, String> {
    let prefix = format!("doc:{uid}:");
    let mut report = BatchReport {
        dropped: parsed.dropped.len(),
        truncated: parsed.entries.iter().filter(|e| e.truncated).count(),
        prefix: prefix.clone(),
        ..Default::default()
    };
    for entry in &parsed.entries {
        let default_label = format!("Entry {}", entry.index);
        let text = if entry.label != default_label {
            format!("{}\n{}", entry.label, entry.text)
        } else {
            entry.text.clone()
        };
        let bundle = Bundle {
            source_kind: SourceKind::Document,
            source_key: format!("{prefix}{}", entry.index),
            first_message_id: 0,
            first_at: msg_date,
            last_at: msg_date,
            text,
            photos: Vec::new(),
            dropped_photos: 0,
            text_truncated: entry.truncated,
            orphan: false,
        };
        let outcome = repo::insert_bundle(pool, &bundle, Some(chat_id)).await?;
        if outcome.inserted {
            report.queued += 1;
        } else if outcome.duplicate {
            report.skipped += 1;
        }
    }
    Ok(report)
}
