//! Grouping ordered Telegram messages into one bundle per person.
//!
//! Pure and shared by all three intake sources (forward, channel, export): no clock, no I/O, no database. A caller
//! hands in the messages in order and gets back the bundles. The rules are deliberately small:
//!
//! * units that share a `media_group_id` form one unit (an album);
//! * a text-bearing unit starts a new bundle, unless the open bundle already holds photos but no text and began
//!   inside the window — then the text joins it (photos before text);
//! * a photo-only unit joins the open bundle inside the window while it holds fewer than ten photos, otherwise it
//!   starts a photo-only bundle;
//! * a bundle that still has no text when it closes is an orphan;
//! * text is capped at 64 KB and photos at ten, and the extras are reported.

use serde::{Deserialize, Serialize};

/// How long after its first post a channel or export bundle still accepts units.
pub const DEFAULT_BUNDLE_WINDOW_SECS: i64 = 120;
/// How long a live forward bundle waits for quiet before it closes.
pub const DEFAULT_BUNDLE_QUIET_SECS: i64 = 20;
/// The most photos one person's bundle keeps.
pub const MAX_BUNDLE_PHOTOS: usize = 10;
/// The most text one person's bundle keeps (characters; 64 KiB of ASCII).
pub const MAX_BUNDLE_TEXT_CHARS: usize = 64 * 1024;

/// Where a bundle came from. The source decides the window and the shape of the source key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Forward,
    Channel,
    Export,
    Document,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Forward => "forward",
            SourceKind::Channel => "channel",
            SourceKind::Export => "export",
            SourceKind::Document => "document",
        }
    }

    pub fn parse(raw: &str) -> Option<SourceKind> {
        match raw {
            "forward" => Some(SourceKind::Forward),
            "channel" => Some(SourceKind::Channel),
            "export" => Some(SourceKind::Export),
            "document" => Some(SourceKind::Document),
            _ => None,
        }
    }
}

/// The kind of a forwarded message's origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginKind {
    Channel,
    User,
    Hidden,
}

/// Where a forwarded message came from, when Telegram tells us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardOrigin {
    pub kind: OriginKind,
    pub chat_id: Option<i64>,
    pub message_id: Option<i64>,
    pub date: Option<i64>,
}

/// One message as the segmenter sees it. `photos` holds opaque references: a Telegram `file_id` for live sources or
/// an absolute path for the export. The segmenter never looks inside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub message_id: i64,
    /// Post date in unix seconds.
    pub date: i64,
    pub media_group_id: Option<String>,
    pub text: Option<String>,
    pub photos: Vec<String>,
    pub origin: Option<ForwardOrigin>,
}

/// One person's text and photos, ready to become a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub source_kind: SourceKind,
    pub source_key: String,
    pub first_message_id: i64,
    pub first_at: i64,
    pub last_at: i64,
    pub text: String,
    pub photos: Vec<String>,
    pub dropped_photos: usize,
    pub text_truncated: bool,
    pub orphan: bool,
}

impl Bundle {
    /// The normalized text hash the queue dedups on. Empty for an orphan.
    pub fn text_hash(&self) -> Option<String> {
        let normalized = normalize_text(&self.text);
        if normalized.is_empty() {
            None
        } else {
            Some(sha256_hex(normalized.as_bytes()))
        }
    }
}

/// How to segment one source's messages.
#[derive(Debug, Clone)]
pub struct SegmentConfig {
    pub source: SourceKind,
    /// The chat the units arrived in (the staff chat for a forward, the channel for a live post).
    pub chat_id: i64,
    /// The normalized channel id for `Channel`/`Export` sources. Ignored for forwards.
    pub channel_id: Option<i64>,
    pub bundle_window_secs: i64,
    pub bundle_quiet_secs: i64,
    pub max_photos: usize,
    pub max_text_chars: usize,
}

impl SegmentConfig {
    pub fn new(source: SourceKind, chat_id: i64) -> Self {
        Self {
            source,
            chat_id,
            channel_id: None,
            bundle_window_secs: DEFAULT_BUNDLE_WINDOW_SECS,
            bundle_quiet_secs: DEFAULT_BUNDLE_QUIET_SECS,
            max_photos: MAX_BUNDLE_PHOTOS,
            max_text_chars: MAX_BUNDLE_TEXT_CHARS,
        }
    }

    pub fn with_channel(mut self, channel_id: i64) -> Self {
        self.channel_id = Some(channel_id);
        self
    }

    /// Override the two collection windows from `[intake]`.
    pub fn with_windows(mut self, bundle_window_secs: i64, bundle_quiet_secs: i64) -> Self {
        self.bundle_window_secs = bundle_window_secs;
        self.bundle_quiet_secs = bundle_quiet_secs;
        self
    }
}

/// Normalize a Telegram channel/supergroup id to the `-100…` form. A bare export id is positive; a live id already
/// carries the prefix. This is what lets a forward of an exported post share the export's source key.
pub fn normalize_channel_id(id: i64) -> i64 {
    if id > 0 {
        -1_000_000_000_000 - id
    } else {
        id
    }
}

fn channel_key(channel_id: i64, message_id: i64) -> String {
    format!("ch:{}:{}", normalize_channel_id(channel_id), message_id)
}

fn forward_key(chat_id: i64, message_id: i64) -> String {
    format!("fw:{}:{}", chat_id, message_id)
}

/// The source key a single message would get, without grouping. Used by the live collector, which accumulates one
/// bundle at a time instead of running the whole segmenter.
pub fn source_key_for(cfg: &SegmentConfig, unit: &Unit) -> String {
    match cfg.source {
        SourceKind::Channel | SourceKind::Export | SourceKind::Document => {
            channel_key(cfg.channel_id.unwrap_or(cfg.chat_id), unit.message_id)
        }
        SourceKind::Forward => match &unit.origin {
            Some(origin) if origin.kind == OriginKind::Channel => match (origin.chat_id, origin.message_id) {
                (Some(chat), Some(message)) => channel_key(chat, message),
                _ => forward_key(cfg.chat_id, unit.message_id),
            },
            _ => forward_key(cfg.chat_id, unit.message_id),
        },
    }
}

/// The post date the windows are measured by. A forward uses the original post date when Telegram gives one.
fn effective_date(unit: &Unit) -> i64 {
    unit.origin.as_ref().and_then(|o| o.date).unwrap_or(unit.date)
}

/// Merge consecutive units that share a `media_group_id` (an album) into one unit.
fn coalesce(units: &[Unit]) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::new();
    for unit in units {
        let same_group = match (&unit.media_group_id, out.last()) {
            (Some(group), Some(last)) => last.media_group_id.as_deref() == Some(group.as_str()),
            _ => false,
        };
        if same_group {
            let last = out.last_mut().expect("checked above");
            last.message_id = last.message_id.min(unit.message_id);
            last.date = last.date.min(unit.date);
            if last.text.as_deref().map_or(true, |t| t.trim().is_empty()) {
                if let Some(text) = unit.text.as_ref().filter(|t| !t.trim().is_empty()) {
                    last.text = Some(text.clone());
                }
            }
            last.photos.extend(unit.photos.iter().cloned());
            if last.origin.is_none() {
                last.origin = unit.origin.clone();
            }
        } else {
            out.push(unit.clone());
        }
    }
    out
}

struct Builder {
    source: SourceKind,
    chat_id: i64,
    channel_id: Option<i64>,
    first_message_id: i64,
    first_origin: Option<ForwardOrigin>,
    first_eff: i64,
    last_eff: i64,
    first_at: i64,
    last_at: i64,
    text: String,
    text_truncated: bool,
    photos: Vec<String>,
    dropped_photos: usize,
}

impl Builder {
    fn new(unit: &Unit) -> Self {
        let eff = effective_date(unit);
        let mut b = Self {
            source: SourceKind::Forward,
            chat_id: 0,
            channel_id: None,
            first_message_id: unit.message_id,
            first_origin: unit.origin.clone(),
            first_eff: eff,
            last_eff: eff,
            first_at: unit.date,
            last_at: unit.date,
            text: String::new(),
            text_truncated: false,
            photos: Vec::new(),
            dropped_photos: 0,
        };
        b.absorb(unit, eff, MAX_BUNDLE_PHOTOS, MAX_BUNDLE_TEXT_CHARS);
        b
    }

    fn from_config(cfg: &SegmentConfig, unit: &Unit) -> Self {
        let mut b = Self::new(unit);
        b.source = cfg.source;
        b.chat_id = cfg.chat_id;
        b.channel_id = cfg.channel_id;
        b
    }

    fn absorb(&mut self, unit: &Unit, eff: i64, max_photos: usize, max_text_chars: usize) {
        if self.text.trim().is_empty() {
            if let Some(text) = unit.text.as_ref().filter(|t| !t.trim().is_empty()) {
                if text.chars().count() > max_text_chars {
                    self.text = text.chars().take(max_text_chars).collect();
                    self.text_truncated = true;
                } else {
                    self.text = text.clone();
                }
            }
        }
        for photo in &unit.photos {
            if self.photos.len() >= max_photos {
                self.dropped_photos += 1;
            } else {
                self.photos.push(photo.clone());
            }
        }
        self.last_eff = eff;
        self.last_at = unit.date;
    }

    fn has_text(&self) -> bool {
        !self.text.trim().is_empty()
    }

    fn within_window(&self, eff: i64, cfg: &SegmentConfig) -> bool {
        if eff < self.first_eff {
            return false;
        }
        match cfg.source {
            SourceKind::Forward => eff - self.last_eff <= cfg.bundle_quiet_secs,
            SourceKind::Channel | SourceKind::Export | SourceKind::Document => eff - self.first_eff <= cfg.bundle_window_secs,
        }
    }

    fn finish(self) -> Bundle {
        let source_key = match self.source {
            SourceKind::Channel | SourceKind::Export | SourceKind::Document => {
                channel_key(self.channel_id.unwrap_or(self.chat_id), self.first_message_id)
            }
            SourceKind::Forward => match &self.first_origin {
                Some(origin) if origin.kind == OriginKind::Channel => match (origin.chat_id, origin.message_id) {
                    (Some(chat), Some(message)) => channel_key(chat, message),
                    _ => forward_key(self.chat_id, self.first_message_id),
                },
                _ => forward_key(self.chat_id, self.first_message_id),
            },
        };
        let orphan = self.text.trim().is_empty();
        Bundle {
            source_kind: self.source,
            source_key,
            first_message_id: self.first_message_id,
            first_at: self.first_at,
            last_at: self.last_at,
            text: self.text,
            photos: self.photos,
            dropped_photos: self.dropped_photos,
            text_truncated: self.text_truncated,
            orphan,
        }
    }
}

/// Group ordered units into one bundle per person.
pub fn segment(units: &[Unit], cfg: &SegmentConfig) -> Vec<Bundle> {
    let coalesced = coalesce(units);
    let mut out: Vec<Bundle> = Vec::new();
    let mut open: Option<Builder> = None;

    for unit in &coalesced {
        let has_text = unit.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);
        let has_photos = !unit.photos.is_empty();
        if !has_text && !has_photos {
            continue;
        }
        let eff = effective_date(unit);

        if has_text {
            let join = open
                .as_ref()
                .map_or(false, |b| !b.has_text() && !b.photos.is_empty() && b.within_window(eff, cfg));
            if join {
                let mut b = open.take().expect("join implies open");
                b.absorb(unit, eff, cfg.max_photos, cfg.max_text_chars);
                open = Some(b);
            } else {
                if let Some(b) = open.take() {
                    out.push(b.finish());
                }
                open = Some(Builder::from_config(cfg, unit));
            }
        } else {
            let join = open.as_ref().map_or(false, |b| {
                b.within_window(eff, cfg) && b.photos.len() < cfg.max_photos
            });
            if join {
                let mut b = open.take().expect("join implies open");
                b.absorb(unit, eff, cfg.max_photos, cfg.max_text_chars);
                open = Some(b);
            } else {
                if let Some(b) = open.take() {
                    out.push(b.finish());
                }
                open = Some(Builder::from_config(cfg, unit));
            }
        }
    }
    if let Some(b) = open.take() {
        out.push(b.finish());
    }
    out
}

/// Collapse whitespace and lowercase, so the same person pasted with different spacing hashes the same.
pub fn normalize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.extend(ch.to_lowercase());
            last_space = false;
        }
    }
    out
}

/// A hex SHA-256 of `bytes`. Kept here so the segmenter and the queue agree on the hash without a second helper.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_unit(id: i64, date: i64, text: &str) -> Unit {
        Unit { message_id: id, date, media_group_id: None, text: Some(text.into()), photos: vec![], origin: None }
    }

    fn photo_unit(id: i64, date: i64, group: Option<&str>) -> Unit {
        Unit { message_id: id, date, media_group_id: group.map(str::to_string), text: None, photos: vec![format!("p{id}")], origin: None }
    }

    fn captioned_album(id: i64, date: i64, group: &str, caption: &str, n: usize) -> Vec<Unit> {
        (0..n)
            .map(|i| Unit {
                message_id: id + i as i64,
                date,
                media_group_id: Some(group.into()),
                text: if i == 0 { Some(caption.into()) } else { None },
                photos: vec![format!("p{}", id + i as i64)],
                origin: None,
            })
            .collect()
    }

    fn cfg(source: SourceKind) -> SegmentConfig {
        SegmentConfig::new(source, -100)
    }

    #[test]
    fn a_captioned_album_is_one_bundle() {
        let units = captioned_album(10, 1000, "g1", "Sara, 30, Tehran", 3);
        let bundles = segment(&units, &cfg(SourceKind::Channel).with_channel(100));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].text, "Sara, 30, Tehran");
        assert_eq!(bundles[0].photos.len(), 3);
        assert_eq!(bundles[0].source_key, "ch:-1000000000100:10");
    }

    #[test]
    fn text_then_photos_join() {
        let mut units = vec![text_unit(1, 1000, "Reza, 40, Shiraz")];
        units.push(photo_unit(2, 1002, None));
        units.push(photo_unit(3, 1003, None));
        let bundles = segment(&units, &cfg(SourceKind::Export));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].photos.len(), 2);
        assert_eq!(bundles[0].text, "Reza, 40, Shiraz");
    }

    #[test]
    fn photos_then_text_join() {
        let units = vec![
            photo_unit(1, 1000, None),
            photo_unit(2, 1001, None),
            text_unit(3, 1002, "Mina, 28, Yazd"),
        ];
        let bundles = segment(&units, &cfg(SourceKind::Export));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].text, "Mina, 28, Yazd");
        assert_eq!(bundles[0].photos.len(), 2);
    }

    #[test]
    fn back_to_back_profiles_split() {
        let units = vec![
            text_unit(1, 1000, "Sara, 30"),
            text_unit(2, 1001, "Reza, 40"),
        ];
        let bundles = segment(&units, &cfg(SourceKind::Export));
        assert_eq!(bundles.len(), 2);
        assert_eq!(bundles[0].text, "Sara, 30");
        assert_eq!(bundles[1].text, "Reza, 40");
    }

    #[test]
    fn an_orphan_photo_bundle_is_flagged() {
        let units = vec![photo_unit(1, 1000, None), photo_unit(2, 1001, None)];
        let bundles = segment(&units, &cfg(SourceKind::Export));
        assert_eq!(bundles.len(), 1);
        assert!(bundles[0].orphan);
        assert_eq!(bundles[0].photos.len(), 2);
        assert!(bundles[0].text_hash().is_none());
    }

    #[test]
    fn more_than_ten_photos_are_capped_and_reported() {
        let units = captioned_album(1, 1000, "g", "Sara", 13);
        let bundles = segment(&units, &cfg(SourceKind::Channel));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].photos.len(), 10);
        assert_eq!(bundles[0].dropped_photos, 3);
    }

    #[test]
    fn text_is_capped_at_64k() {
        let long = "x".repeat(MAX_BUNDLE_TEXT_CHARS + 5);
        let bundles = segment(&[text_unit(1, 1000, &long)], &cfg(SourceKind::Export));
        assert_eq!(bundles[0].text.chars().count(), MAX_BUNDLE_TEXT_CHARS);
        assert!(bundles[0].text_truncated);
    }

    #[test]
    fn export_albums_group_by_same_timestamp() {
        // The export parser tags consecutive same-timestamp photos with one synthetic group id.
        let units = vec![
            Unit { message_id: 1, date: 1000, media_group_id: Some("ts:1000".into()), text: Some("Sara".into()), photos: vec!["a".into()], origin: None },
            Unit { message_id: 2, date: 1000, media_group_id: Some("ts:1000".into()), text: None, photos: vec!["b".into()], origin: None },
        ];
        let bundles = segment(&units, &cfg(SourceKind::Export));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].photos.len(), 2);
    }

    #[test]
    fn a_forward_of_a_channel_post_shares_the_channel_key() {
        let mut unit = text_unit(50, 1000, "Sara");
        unit.origin = Some(ForwardOrigin { kind: OriginKind::Channel, chat_id: Some(1234567890), message_id: Some(7), date: Some(900) });
        let bundles = segment(&[unit], &cfg(SourceKind::Forward));
        assert_eq!(bundles[0].source_key, "ch:-1001234567890:7");
    }

    #[test]
    fn a_user_forward_uses_the_forward_key() {
        let mut unit = text_unit(50, 1000, "Sara");
        unit.origin = Some(ForwardOrigin { kind: OriginKind::User, chat_id: Some(5), message_id: Some(1), date: None });
        let bundles = segment(&[unit], &SegmentConfig::new(SourceKind::Forward, -200));
        assert_eq!(bundles[0].source_key, "fw:-200:50");
    }

    #[test]
    fn channel_id_normalization_is_idempotent() {
        assert_eq!(normalize_channel_id(1234567890), -1001234567890);
        assert_eq!(normalize_channel_id(-1001234567890), -1001234567890);
    }

    #[test]
    fn quiet_window_closes_a_forward_bundle() {
        let units = vec![text_unit(1, 1000, "Sara"), text_unit(2, 1030, "Reza")];
        let bundles = segment(&units, &SegmentConfig::new(SourceKind::Forward, -200));
        assert_eq!(bundles.len(), 2, "30s of quiet splits two forwards");
    }

    #[test]
    fn normalize_collapses_spacing_and_case() {
        assert_eq!(normalize_text("  Sara   Lives\nIn Tehran "), "sara lives in tehran");
    }
}
