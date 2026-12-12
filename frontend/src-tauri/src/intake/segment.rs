//! Grouping ordered Telegram messages into one bundle per person.
//!
//! Pure and shared by the export, document and forward paths: no clock, no I/O, no database. A caller hands in the
//! messages in order and gets back the bundles. The invariant is that every text-bearing unit is exactly one
//! person (an *anchor*); photos are the unknowns, and a photo is never placed on a person without evidence.
//!
//! * units that share a `media_group_id` form one unit (an album) and are never split;
//! * a captioned unit is an anchor that already owns its own photos;
//! * each maximal run of photo-only units sits between a previous anchor (A) and a next anchor (B). A unit can
//!   only go to an anchor that is *in reach*: inside the post-date window for channel and export sources, or
//!   connected by gaps no longer than the quiet time for forwards. A unit in reach of one anchor goes to it;
//!   a unit in reach of neither is an orphan;
//! * a unit in reach of both is cut between A and B at the clearly largest gap in the run (see
//!   [`CLEAR_CUT_MIN_MARGIN_SECS`] and [`CLEAR_CUT_RATIO`]);
//! * where no gap stands out, the channel's own layout decides: photos-before or photos-after is inferred from the
//!   runs that did cut clearly and applied only when one layout explains [`CONVENTION_MIN_SHARE_PCT`] percent of
//!   at least [`CONVENTION_MIN_SAMPLES`] of them;
//! * anything still undecided is left unplaced and becomes an orphan photo bundle. A missing photo is better than
//!   a wrong one;
//! * text is capped at 64 KB and photos at ten, and the extras are reported.
//!
//! [`segment_with_report`] also returns an [`AssociationReport`] so a dry run can show how every photo was placed.

use serde::{Deserialize, Serialize};

/// How long after its first post a channel or export bundle still accepts units.
pub const DEFAULT_BUNDLE_WINDOW_SECS: i64 = 120;
/// How long a live forward bundle waits for quiet before it closes.
pub const DEFAULT_BUNDLE_QUIET_SECS: i64 = 20;
/// The most photos one person's bundle keeps.
pub const MAX_BUNDLE_PHOTOS: usize = 10;
/// The most text one person's bundle keeps (characters; 64 KiB of ASCII).
pub const MAX_BUNDLE_TEXT_CHARS: usize = 64 * 1024;
/// A cut between two profiles is clear when its gap beats the runner-up by at least this many seconds...
pub const CLEAR_CUT_MIN_MARGIN_SECS: i64 = 3;
/// ...and is at least this many times the runner-up.
pub const CLEAR_CUT_RATIO: i64 = 2;
/// The fewest clear runs needed before a channel's photo layout is trusted.
pub const CONVENTION_MIN_SAMPLES: usize = 5;
/// The share (percent) of clear runs one layout must explain before it is trusted.
pub const CONVENTION_MIN_SHARE_PCT: usize = 90;

/// Where a channel puts a person's photos relative to the profile text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhotoConvention {
    /// Photos come before the profile message.
    Before,
    /// Photos come after the profile message.
    After,
}

/// How the photo-only units of one segmentation were placed. Counts are in units (an album is one unit).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AssociationReport {
    /// Maximal runs of photo-only units between two profiles.
    pub runs: usize,
    pub photo_units: usize,
    /// Placed because only one profile was in reach.
    pub by_window: usize,
    /// Placed by the clearly largest gap between two profiles.
    pub by_gap: usize,
    /// Placed by the channel's inferred layout.
    pub by_convention: usize,
    /// Left unplaced: the units became orphan photo bundles.
    pub unplaced: usize,
    /// Clear runs that went entirely to the following profile (photos before text).
    pub clear_before: usize,
    /// Clear runs that went entirely to the preceding profile (photos after text).
    pub clear_after: usize,
    /// Clear runs that were split between the two profiles.
    pub clear_mixed: usize,
    /// The layout inferred from the clear runs, when one is trusted.
    pub convention: Option<PhotoConvention>,
}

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

fn has_text(unit: &Unit) -> bool {
    unit.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// The anchor before the run.
    Prev,
    /// The anchor after the run.
    Next,
}

/// A maximal run of photo-only units, `units[start..end]`, with the anchors on either side when there are any.
struct Run {
    start: usize,
    end: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Which anchors can reach each unit of `run`: `(reaches_prev, reaches_next)`.
fn reach(units: &[Unit], run: &Run, cfg: &SegmentConfig) -> Vec<(bool, bool)> {
    let len = run.end - run.start;
    let mut out = vec![(false, false); len];
    let prev_at = run.prev.map(|i| effective_date(&units[i]));
    let next_at = run.next.map(|i| effective_date(&units[i]));
    match cfg.source {
        SourceKind::Forward => {
            if let Some(mut last) = prev_at {
                let mut ok = true;
                for (k, slot) in out.iter_mut().enumerate() {
                    let at = effective_date(&units[run.start + k]);
                    let gap = at - last;
                    ok = ok && (0..=cfg.bundle_quiet_secs).contains(&gap);
                    slot.0 = ok;
                    last = at;
                }
            }
            if let Some(mut last) = next_at {
                let mut ok = true;
                for k in (0..len).rev() {
                    let at = effective_date(&units[run.start + k]);
                    let gap = last - at;
                    ok = ok && (0..=cfg.bundle_quiet_secs).contains(&gap);
                    out[k].1 = ok;
                    last = at;
                }
            }
        }
        SourceKind::Channel | SourceKind::Export | SourceKind::Document => {
            for (k, slot) in out.iter_mut().enumerate() {
                let at = effective_date(&units[run.start + k]);
                if let Some(a) = prev_at {
                    slot.0 = (0..=cfg.bundle_window_secs).contains(&(at - a));
                }
                if let Some(b) = next_at {
                    slot.1 = (0..=cfg.bundle_window_secs).contains(&(b - at));
                }
            }
        }
    }
    out
}

/// A run that still needs a cut: the units `lo..hi` (run-local) are in reach of both anchors, and the cut may fall
/// at any `c` in `lo..=hi` (units before `c` go to the previous anchor, the rest to the next one).
struct Pending {
    run: usize,
    lo: usize,
    hi: usize,
}

fn infer_convention(report: &AssociationReport) -> Option<PhotoConvention> {
    let total = report.clear_before + report.clear_after;
    if total < CONVENTION_MIN_SAMPLES {
        return None;
    }
    if report.clear_before * 100 >= total * CONVENTION_MIN_SHARE_PCT {
        Some(PhotoConvention::Before)
    } else if report.clear_after * 100 >= total * CONVENTION_MIN_SHARE_PCT {
        Some(PhotoConvention::After)
    } else {
        None
    }
}

/// One bundle from its member units in message order. `text_from` is the anchor, if any.
fn make_bundle(cfg: &SegmentConfig, members: &[&Unit], text_from: Option<&Unit>) -> Bundle {
    let first = members[0];
    let (text, text_truncated) = match text_from.and_then(|u| u.text.as_ref()).filter(|t| !t.trim().is_empty()) {
        Some(text) if text.chars().count() > cfg.max_text_chars => (text.chars().take(cfg.max_text_chars).collect(), true),
        Some(text) => (text.clone(), false),
        None => (String::new(), false),
    };
    let mut photos: Vec<String> = Vec::new();
    let mut dropped_photos = 0usize;
    for unit in members {
        for photo in &unit.photos {
            if photos.len() >= cfg.max_photos {
                dropped_photos += 1;
            } else {
                photos.push(photo.clone());
            }
        }
    }
    let orphan = text.trim().is_empty();
    Bundle {
        source_kind: cfg.source,
        source_key: source_key_for(cfg, first),
        first_message_id: first.message_id,
        first_at: members.iter().map(|u| u.date).min().unwrap_or(first.date),
        last_at: members.iter().map(|u| u.date).max().unwrap_or(first.date),
        text,
        photos,
        dropped_photos,
        text_truncated,
        orphan,
    }
}

/// Group ordered units into one bundle per person.
pub fn segment(units: &[Unit], cfg: &SegmentConfig) -> Vec<Bundle> {
    segment_with_report(units, cfg).0
}

/// Like [`segment`], and also report how the photos were placed.
pub fn segment_with_report(units: &[Unit], cfg: &SegmentConfig) -> (Vec<Bundle>, AssociationReport) {
    let units: Vec<Unit> = coalesce(units).into_iter().filter(|u| has_text(u) || !u.photos.is_empty()).collect();
    let n = units.len();
    let is_anchor: Vec<bool> = units.iter().map(has_text).collect();

    // The maximal runs of photo-only units.
    let mut runs: Vec<Run> = Vec::new();
    let mut i = 0;
    while i < n {
        if is_anchor[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && !is_anchor[i] {
            i += 1;
        }
        runs.push(Run { start, end: i, prev: start.checked_sub(1), next: (i < n).then_some(i) });
    }

    let mut report = AssociationReport { runs: runs.len(), ..Default::default() };
    let mut dest: Vec<Option<Dest>> = vec![None; n];
    let mut pending: Vec<Pending> = Vec::new();
    let mut cached: Vec<Vec<(bool, bool)>> = Vec::with_capacity(runs.len());

    // Pass 1: place every unit that only one anchor can reach, and cut the runs whose gaps are clear.
    for (r, run) in runs.iter().enumerate() {
        let reaches = reach(&units, run, cfg);
        let len = run.end - run.start;
        report.photo_units += len;
        let mut lo = usize::MAX;
        let mut hi = 0usize;
        for (k, (a, b)) in reaches.iter().enumerate() {
            match (a, b) {
                (true, false) => {
                    dest[run.start + k] = Some(Dest::Prev);
                    report.by_window += 1;
                }
                (false, true) => {
                    dest[run.start + k] = Some(Dest::Next);
                    report.by_window += 1;
                }
                (true, true) => {
                    lo = lo.min(k);
                    hi = hi.max(k + 1);
                }
                (false, false) => {}
            }
        }
        if lo != usize::MAX {
            // Both anchors exist here. The cut positions are `lo..=hi`; the gap at `c` is the one just before unit `c`.
            let a_at = effective_date(&units[run.prev.expect("reach by both implies a previous anchor")]);
            let b_at = effective_date(&units[run.next.expect("reach by both implies a next anchor")]);
            let mut times: Vec<i64> = Vec::with_capacity(len + 2);
            times.push(a_at);
            times.extend((run.start..run.end).map(|u| effective_date(&units[u])));
            times.push(b_at);
            let gaps: Vec<(usize, i64)> = (lo..=hi).map(|c| (c, (times[c + 1] - times[c]).max(0))).collect();
            let (best_c, best) = gaps.iter().copied().max_by_key(|&(_, g)| g).expect("a cut position exists");
            let second = gaps.iter().filter(|&&(c, _)| c != best_c).map(|&(_, g)| g).max().unwrap_or(0);
            let clear = best - second >= CLEAR_CUT_MIN_MARGIN_SECS && best >= second * CLEAR_CUT_RATIO;
            if clear {
                for k in lo..hi {
                    if reaches[k] == (true, true) {
                        dest[run.start + k] = Some(if k < best_c { Dest::Prev } else { Dest::Next });
                        report.by_gap += 1;
                    }
                }
                if best_c == lo {
                    report.clear_before += 1;
                } else if best_c == hi {
                    report.clear_after += 1;
                } else {
                    report.clear_mixed += 1;
                }
            } else {
                pending.push(Pending { run: r, lo, hi });
            }
        }
        cached.push(reaches);
    }

    // Pass 2: the undecided runs follow the channel's layout when one is trusted; otherwise they stay unplaced.
    report.convention = infer_convention(&report);
    for p in &pending {
        let run = &runs[p.run];
        let side = match report.convention {
            Some(PhotoConvention::Before) => Some(Dest::Next),
            Some(PhotoConvention::After) => Some(Dest::Prev),
            None => None,
        };
        let Some(side) = side else { continue };
        for k in p.lo..p.hi {
            if cached[p.run][k] == (true, true) {
                dest[run.start + k] = Some(side);
                report.by_convention += 1;
            }
        }
    }
    report.unplaced = (0..n).filter(|&u| !is_anchor[u] && dest[u].is_none()).count();

    // Hand each placed unit to its anchor.
    let mut before_of: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut after_of: Vec<Vec<usize>> = vec![Vec::new(); n];
    for run in &runs {
        for u in run.start..run.end {
            match dest[u] {
                Some(Dest::Prev) => after_of[run.prev.expect("placed on a previous anchor")].push(u),
                Some(Dest::Next) => before_of[run.next.expect("placed on a next anchor")].push(u),
                None => {}
            }
        }
    }

    // Emit the bundles in message order; contiguous unplaced units form one orphan bundle.
    let mut out: Vec<Bundle> = Vec::new();
    let mut loose: Vec<usize> = Vec::new();
    let flush = |loose: &mut Vec<usize>, out: &mut Vec<Bundle>| {
        if !loose.is_empty() {
            let members: Vec<&Unit> = loose.iter().map(|&u| &units[u]).collect();
            out.push(make_bundle(cfg, &members, None));
            loose.clear();
        }
    };
    for u in 0..n {
        if !is_anchor[u] && dest[u].is_none() {
            loose.push(u);
            continue;
        }
        flush(&mut loose, &mut out);
        if is_anchor[u] {
            let mut members: Vec<&Unit> = before_of[u].iter().map(|&x| &units[x]).collect();
            members.push(&units[u]);
            members.extend(after_of[u].iter().map(|&x| &units[x]));
            out.push(make_bundle(cfg, &members, Some(&units[u])));
        }
    }
    flush(&mut loose, &mut out);
    (out, report)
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

    fn export_cfg() -> SegmentConfig {
        SegmentConfig::new(SourceKind::Export, 0).with_channel(1)
    }

    #[test]
    fn photos_before_text_are_not_taken_by_the_previous_profile() {
        // Sara is posted, then Reza's photos, then Reza. Greedy joining used to hand Reza's photos to Sara.
        let units = vec![
            text_unit(1, 1000, "Sara, 30"),
            photo_unit(2, 1050, None),
            photo_unit(3, 1051, None),
            text_unit(4, 1052, "Reza, 40"),
        ];
        let (bundles, report) = segment_with_report(&units, &export_cfg());
        assert_eq!(bundles.len(), 2);
        assert!(bundles[0].photos.is_empty(), "Sara gets none");
        assert_eq!(bundles[1].photos, vec!["p2", "p3"]);
        assert_eq!(report.by_gap, 2);
        assert_eq!(report.clear_before, 1);
    }

    #[test]
    fn photos_after_text_stay_with_their_profile() {
        let units = vec![
            text_unit(1, 1000, "Sara, 30"),
            photo_unit(2, 1001, None),
            photo_unit(3, 1002, None),
            text_unit(4, 1100, "Reza, 40"),
        ];
        let (bundles, report) = segment_with_report(&units, &export_cfg());
        assert_eq!(bundles[0].photos, vec!["p2", "p3"]);
        assert!(bundles[1].photos.is_empty());
        assert_eq!(report.clear_after, 1);
    }

    #[test]
    fn a_run_between_two_profiles_is_cut_at_its_largest_gap() {
        let units = vec![
            text_unit(1, 1000, "Sara, 30"),
            photo_unit(2, 1001, None),
            photo_unit(3, 1002, None),
            photo_unit(4, 1090, None),
            photo_unit(5, 1091, None),
            text_unit(6, 1092, "Reza, 40"),
        ];
        let (bundles, report) = segment_with_report(&units, &export_cfg());
        assert_eq!(bundles[0].photos, vec!["p2", "p3"]);
        assert_eq!(bundles[1].photos, vec!["p4", "p5"]);
        assert_eq!(report.clear_mixed, 1);
    }

    #[test]
    fn an_album_is_never_split_across_profiles() {
        let mut units = vec![text_unit(1, 1000, "Sara, 30")];
        units.push(photo_unit(2, 1060, Some("g")));
        units.push(photo_unit(3, 1060, Some("g")));
        units.push(text_unit(4, 1061, "Reza, 40"));
        let bundles = segment(&units, &export_cfg());
        assert!(bundles[0].photos.is_empty());
        assert_eq!(bundles[1].photos.len(), 2);
    }

    #[test]
    fn an_ambiguous_run_with_no_known_layout_is_left_unplaced() {
        // Sara 1000, a photo at 1002, Reza 1004: the two gaps tie and the channel has no layout yet.
        let units = vec![text_unit(1, 1000, "Sara"), photo_unit(2, 1002, None), text_unit(3, 1004, "Reza")];
        let (bundles, report) = segment_with_report(&units, &export_cfg());
        assert_eq!(bundles.len(), 3);
        assert!(bundles[0].photos.is_empty() && bundles[2].photos.is_empty());
        assert!(bundles[1].orphan);
        assert_eq!(bundles[1].photos, vec!["p2"]);
        assert_eq!(report.unplaced, 1);
        assert_eq!(report.convention, None);
    }

    /// `n` photos-before profiles posted 100 s apart. Every run after the first has both neighbours in reach and
    /// cuts clearly toward the following profile (the first run has no previous profile, so it is not evidence).
    fn photos_before_channel(n: usize) -> Vec<Unit> {
        let mut units = Vec::new();
        let mut id = 1;
        for k in 0..n {
            let base = 100 * (k as i64 + 1);
            units.push(photo_unit(id, base + 50, None));
            units.push(text_unit(id + 1, base + 52, &format!("Person {k}")));
            id += 2;
        }
        units
    }

    #[test]
    fn a_trusted_layout_resolves_ambiguous_runs() {
        let mut units = photos_before_channel(7);
        // An ambiguous run far from the rest: a profile, a photo 2 s later, the next profile 2 s after that.
        units.push(text_unit(99, 90_000, "Before last"));
        units.push(photo_unit(100, 90_002, None));
        units.push(text_unit(101, 90_004, "Last"));
        let (bundles, report) = segment_with_report(&units, &export_cfg());
        assert_eq!(report.convention, Some(PhotoConvention::Before));
        assert_eq!(report.by_convention, 1);
        let last = bundles.last().unwrap();
        assert_eq!(last.text, "Last");
        assert_eq!(last.photos, vec!["p100"]);
    }

    #[test]
    fn a_split_layout_is_not_trusted() {
        // Three clear photos-before runs...
        let mut units = photos_before_channel(4);
        // ...and three clear photos-after runs: 3 against 3 is not 90%.
        let base = 500_000;
        for k in 0..4i64 {
            let t = base + 100 * k;
            units.push(text_unit(1000 + 2 * k, t, &format!("After {k}")));
            if k < 3 {
                units.push(photo_unit(1001 + 2 * k, t + 1, None));
            }
        }
        let (_, report) = segment_with_report(&units, &export_cfg());
        assert_eq!(report.clear_before, 3);
        assert_eq!(report.clear_after, 3);
        assert_eq!(report.convention, None);
    }

    #[test]
    fn a_photo_out_of_reach_of_both_profiles_is_an_orphan() {
        let units = vec![text_unit(1, 1000, "Sara"), photo_unit(2, 1200, None), text_unit(3, 1500, "Reza")];
        let bundles = segment(&units, &export_cfg());
        assert_eq!(bundles.len(), 3);
        assert!(bundles[1].orphan);
    }

    #[test]
    fn a_leading_or_trailing_run_goes_to_the_only_profile_in_reach() {
        let units = vec![photo_unit(1, 1000, None), text_unit(2, 1010, "Sara"), photo_unit(3, 1020, None)];
        let bundles = segment(&units, &export_cfg());
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].photos, vec!["p1", "p3"]);
        assert_eq!(bundles[0].first_message_id, 1, "the key still follows the bundle's first message");
    }

    #[test]
    fn photos_over_the_cap_are_dropped_and_reported_not_spilled_into_a_new_row() {
        let mut units = vec![text_unit(1, 1000, "Sara")];
        for i in 0..11 {
            units.push(photo_unit(2 + i, 1001, None));
        }
        let units_len = units.len();
        let mut units = units;
        // Distinct timestamps so they are separate units, all after Sara.
        for (k, u) in units.iter_mut().enumerate().skip(1) {
            u.date = 1000 + k as i64;
        }
        assert_eq!(units_len, 12);
        let bundles = segment(&units, &export_cfg());
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].photos.len(), 10);
        assert_eq!(bundles[0].dropped_photos, 1);
    }

    #[test]
    fn forward_runs_use_the_quiet_gap_between_original_post_dates() {
        let mut units = vec![
            text_unit(1, 5000, "Sara"),
            photo_unit(2, 5001, None),
            photo_unit(3, 5002, None),
            text_unit(4, 5003, "Reza"),
        ];
        // Original post dates are far apart even though everything arrived in a burst.
        let origin = |d: i64| Some(ForwardOrigin { kind: OriginKind::Hidden, chat_id: None, message_id: None, date: Some(d) });
        units[0].origin = origin(100);
        units[1].origin = origin(200);
        units[2].origin = origin(201);
        units[3].origin = origin(202);
        let mut cfg = SegmentConfig::new(SourceKind::Forward, -200);
        cfg.bundle_quiet_secs = 20;
        let bundles = segment(&units, &cfg);
        // Sara's text is 100 s from the photos: only Reza is in reach, so the photos are Reza's.
        assert!(bundles[0].photos.is_empty());
        assert_eq!(bundles[1].photos, vec!["p2", "p3"]);
    }
}
