//! Reading a Telegram Desktop JSON export (`result.json`) into ordered [`Unit`]s.
//!
//! The export is the one-off backfill source. It has no media-group ids, so consecutive photo messages that share a
//! timestamp are tagged with one synthetic group id and the segmenter folds them into one album. A photo whose file
//! is missing from the export directory is dropped (and counted); a service message is skipped. Nothing here writes
//! to the database — the importer in [`super::repo`] does.

use std::path::Path;

use serde_json::Value;

use super::segment::Unit;

/// What one export directory held.
#[derive(Debug, Clone)]
pub struct ExportChannel {
    /// The bare channel id the export names (positive). The segmenter normalizes it to the `-100…` form.
    pub channel_id: i64,
    pub units: Vec<Unit>,
    /// Service messages that carried no person.
    pub skipped_service: usize,
    /// Photo references whose file was not on disk.
    pub skipped_missing: usize,
}

fn parse_date(message: &Value) -> i64 {
    if let Some(raw) = message.get("date_unixtime").and_then(Value::as_str) {
        if let Ok(seconds) = raw.parse::<i64>() {
            return seconds;
        }
    }
    if let Some(raw) = message.get("date").and_then(Value::as_str) {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
            return dt.and_utc().timestamp();
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
            return dt.timestamp();
        }
    }
    0
}

/// Telegram stores `text` either as a plain string or as an array of entities, each with a `text` field.
fn parse_text(message: &Value) -> Option<String> {
    match message.get("text") {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| text.clone())
        }
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(text) => out.push_str(text),
                    Value::Object(_) => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                    _ => {}
                }
            }
            (!out.trim().is_empty()).then_some(out)
        }
        _ => None,
    }
}

/// The photo paths one message references, resolved against the export directory. Missing files are reported.
fn photos_of(message: &Value, export_dir: &Path, missing: &mut usize) -> Vec<String> {
    let mut paths = Vec::new();
    let mut push = |relative: &str| {
        let path = export_dir.join(relative);
        if path.is_file() {
            paths.push(path.to_string_lossy().to_string());
        } else {
            *missing += 1;
        }
    };
    if let Some(photo) = message.get("photo").and_then(Value::as_str) {
        push(photo);
    }
    if let Some(file) = message.get("file").and_then(Value::as_str) {
        let is_image = message
            .get("mime_type")
            .and_then(Value::as_str)
            .map(|mime| mime.starts_with("image/"))
            .unwrap_or(false);
        if is_image {
            push(file);
        }
    }
    paths
}

/// Parse the export directory's `result.json`.
pub fn parse_export(json: &str, export_dir: &Path) -> Result<ExportChannel, String> {
    let root: Value = serde_json::from_str(json).map_err(|e| format!("the export is not valid JSON: {e}"))?;
    let channel_id = root
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "the export has no channel id".to_string())?;
    let messages = root
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "the export has no messages array".to_string())?;

    let mut units: Vec<Unit> = Vec::new();
    let mut skipped_service = 0usize;
    let mut skipped_missing = 0usize;
    for message in messages {
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("message");
        if kind != "message" {
            skipped_service += 1;
            continue;
        }
        let Some(id) = message.get("id").and_then(Value::as_i64) else {
            skipped_service += 1;
            continue;
        };
        let text = parse_text(message);
        let photos = photos_of(message, export_dir, &mut skipped_missing);
        if text.is_none() && photos.is_empty() {
            continue;
        }
        units.push(Unit {
            message_id: id,
            date: parse_date(message),
            media_group_id: None,
            text,
            photos,
            origin: None,
        });
    }

    assign_timestamp_albums(&mut units);
    Ok(ExportChannel { channel_id, units, skipped_service, skipped_missing })
}

/// Tag runs of consecutive photo-bearing messages that share a timestamp with one synthetic group id, so the
/// segmenter folds them into a single album. A text-only message breaks the run.
fn assign_timestamp_albums(units: &mut [Unit]) {
    let mut run_date: Option<i64> = None;
    let mut run_id = 0usize;
    for unit in units.iter_mut() {
        if unit.photos.is_empty() {
            run_date = None;
            continue;
        }
        match run_date {
            Some(date) if date == unit.date => {
                unit.media_group_id = Some(format!("ts:{date}:{run_id}"));
            }
            _ => {
                run_id += 1;
                run_date = Some(unit.date);
                unit.media_group_id = Some(format!("ts:{}:{run_id}", unit.date));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intake::segment::{segment, SegmentConfig, SourceKind};
    use std::fs;

    fn write(dir: &Path, name: &str, bytes: &[u8]) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn string_and_entity_array_text_are_both_read() {
        let dir = tempfile::tempdir().unwrap();
        let json = r#"{
            "id": 1234567890,
            "messages": [
                {"id": 1, "type": "message", "date_unixtime": "1000", "text": "Sara, 30"},
                {"id": 2, "type": "message", "date_unixtime": "2000", "text": [{"type": "plain", "text": "Reza"}, {"type": "plain", "text": ", 40"}]}
            ]
        }"#;
        let export = parse_export(json, dir.path()).unwrap();
        assert_eq!(export.units.len(), 2);
        assert_eq!(export.units[0].text.as_deref(), Some("Sara, 30"));
        assert_eq!(export.units[1].text.as_deref(), Some("Reza, 40"));
    }

    #[test]
    fn photo_and_image_file_are_both_collected() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "photos/a.jpg", b"jpeg");
        write(dir.path(), "files/b.jpg", b"jpeg");
        write(dir.path(), "files/doc.pdf", b"pdf");
        let json = r#"{
            "id": 1,
            "messages": [
                {"id": 1, "type": "message", "date_unixtime": "1000", "text": "Sara", "photo": "photos/a.jpg"},
                {"id": 2, "type": "message", "date_unixtime": "1001", "file": "files/b.jpg", "mime_type": "image/jpeg"},
                {"id": 3, "type": "message", "date_unixtime": "1002", "file": "files/doc.pdf", "mime_type": "application/pdf", "text": "Reza"}
            ]
        }"#;
        let export = parse_export(json, dir.path()).unwrap();
        assert_eq!(export.units[0].photos.len(), 1);
        assert_eq!(export.units[1].photos.len(), 1);
        assert!(export.units[2].photos.is_empty(), "a pdf is not a photo");
    }

    #[test]
    fn missing_files_and_service_messages_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let json = r#"{
            "id": 1,
            "messages": [
                {"id": 1, "type": "service", "date_unixtime": "1000", "action": "create"},
                {"id": 2, "type": "message", "date_unixtime": "1001", "photo": "photos/missing.jpg"},
                {"id": 3, "type": "message", "date_unixtime": "1002", "text": "Sara"}
            ]
        }"#;
        let export = parse_export(json, dir.path()).unwrap();
        assert_eq!(export.skipped_service, 1);
        assert_eq!(export.skipped_missing, 1);
        assert_eq!(export.units.len(), 1, "the missing-photo message had no text and is dropped");
        assert_eq!(export.units[0].text.as_deref(), Some("Sara"));
    }

    #[test]
    fn the_channel_id_is_normalized_into_the_source_key() {
        let dir = tempfile::tempdir().unwrap();
        let json = r#"{"id": 1234567890, "messages": [{"id": 7, "type": "message", "date_unixtime": "1000", "text": "Sara"}]}"#;
        let export = parse_export(json, dir.path()).unwrap();
        let cfg = SegmentConfig::new(SourceKind::Export, 0).with_channel(export.channel_id);
        let bundles = segment(&export.units, &cfg);
        assert_eq!(bundles[0].source_key, "ch:-1001234567890:7");
    }

    #[test]
    fn consecutive_same_timestamp_photos_form_one_album() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "p1.jpg", b"a");
        write(dir.path(), "p2.jpg", b"b");
        let json = r#"{
            "id": 1,
            "messages": [
                {"id": 1, "type": "message", "date_unixtime": "1000", "text": "Sara", "photo": "p1.jpg"},
                {"id": 2, "type": "message", "date_unixtime": "1000", "photo": "p2.jpg"}
            ]
        }"#;
        let export = parse_export(json, dir.path()).unwrap();
        let cfg = SegmentConfig::new(SourceKind::Export, 0).with_channel(1);
        let bundles = segment(&export.units, &cfg);
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].photos.len(), 2);
        assert_eq!(bundles[0].text, "Sara");
    }
}
