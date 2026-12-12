//! `matchwise import-channel`: read a Telegram Desktop export and write its posts into the intake queue.
//!
//! Re-running is idempotent through `source_key` (and normalized text). `--dry-run` parses and segments the export
//! and reports the counts without writing anything. The export directory must stay in place until the backlog is
//! processed, because the queued rows reference the photo files by absolute path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sqlx::SqlitePool;

use super::export::parse_export;
use super::repo;
use super::segment::{segment_with_report, AssociationReport, Bundle, PhotoConvention, SegmentConfig, SourceKind};
use crate::runtime::config;

#[derive(Debug, Clone, Default, Serialize)]
pub struct ImportReport {
    pub messages: usize,
    pub bundles: usize,
    pub orphans: usize,
    pub duplicates: usize,
    pub inserted: usize,
    pub skipped_service: usize,
    pub skipped_missing: usize,
    pub dry_run: bool,
    /// How the export's photos were matched to profiles.
    pub association: AssociationReport,
}

/// Parse and segment the export directory's `result.json`.
pub fn read_export(export_dir: &Path) -> Result<(Vec<Bundle>, usize, usize, usize), String> {
    read_export_with_window(export_dir, None)
}

/// Like [`read_export`], with the `[intake].bundle_window_secs` value supplied by the caller.
pub fn read_export_with_window(export_dir: &Path, bundle_window_secs: Option<i64>) -> Result<(Vec<Bundle>, usize, usize, usize), String> {
    let (bundles, _association, messages, skipped_service, skipped_missing) = read_export_with_report(export_dir, bundle_window_secs)?;
    Ok((bundles, messages, skipped_service, skipped_missing))
}

/// Like [`read_export_with_window`], and also report how the photos were associated with profiles.
pub fn read_export_with_report(
    export_dir: &Path,
    bundle_window_secs: Option<i64>,
) -> Result<(Vec<Bundle>, AssociationReport, usize, usize, usize), String> {
    let path = export_dir.join("result.json");
    let json = std::fs::read_to_string(&path).map_err(|e| format!("{} could not be read: {e}", path.display()))?;
    let export = parse_export(&json, export_dir)?;
    let mut cfg = SegmentConfig::new(SourceKind::Export, 0).with_channel(export.channel_id);
    if let Some(window) = bundle_window_secs {
        cfg.bundle_window_secs = window;
    }
    let (bundles, association) = segment_with_report(&export.units, &cfg);
    Ok((bundles, association, export.units.len(), export.skipped_service, export.skipped_missing))
}

/// Import the export into the queue. With `dry_run`, nothing is written.
pub async fn import_channel(pool: &SqlitePool, export_dir: &Path, dry_run: bool) -> Result<ImportReport, String> {
    import_channel_with(pool, export_dir, dry_run, None).await
}

/// Like [`import_channel`], with the `[intake].bundle_window_secs` value supplied by the caller.
pub async fn import_channel_with(pool: &SqlitePool, export_dir: &Path, dry_run: bool, bundle_window_secs: Option<i64>) -> Result<ImportReport, String> {
    let (bundles, association, messages, skipped_service, skipped_missing) = read_export_with_report(export_dir, bundle_window_secs)?;
    let mut report = ImportReport {
        messages,
        bundles: bundles.len(),
        orphans: bundles.iter().filter(|b| b.orphan).count(),
        skipped_service,
        skipped_missing,
        dry_run,
        association,
        ..Default::default()
    };
    if dry_run {
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut seen_hashes: HashSet<String> = HashSet::new();
        for bundle in &bundles {
            let key_seen = !seen_keys.insert(bundle.source_key.clone());
            let hash_seen = match bundle.text_hash() {
                Some(hash) => !seen_hashes.insert(hash.clone()) || repo::text_hash_seen(pool, &hash).await?,
                None => false,
            };
            if key_seen || hash_seen || source_key_seen(pool, &bundle.source_key).await? {
                report.duplicates += 1;
            } else {
                report.inserted += 1;
            }
        }
        return Ok(report);
    }
    for bundle in &bundles {
        let outcome = repo::insert_bundle(pool, bundle, None).await?;
        if outcome.inserted {
            report.inserted += 1;
        } else if outcome.duplicate {
            report.duplicates += 1;
        }
    }
    Ok(report)
}

async fn source_key_seen(pool: &SqlitePool, key: &str) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mm_intake_queue WHERE org_id=? AND source_key=?")
        .bind(crate::mm::repository::ORG)
        .bind(key)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(count > 0)
}

fn print_report(report: &ImportReport) {
    let prefix = if report.dry_run { "dry run: " } else { "" };
    println!(
        "{prefix}imported {} of {} bundles from {} messages (orphans {}, duplicates {}, missing files {}, service messages {})",
        if report.dry_run { report.inserted } else { report.inserted },
        report.bundles,
        report.messages,
        report.orphans,
        report.duplicates,
        report.skipped_missing,
        report.skipped_service,
    );
    let a = &report.association;
    let layout = match a.convention {
        Some(PhotoConvention::Before) => "photos before the profile",
        Some(PhotoConvention::After) => "photos after the profile",
        None => "no dominant layout",
    };
    println!(
        "{prefix}photo association over {} photo posts in {} runs: by reach {}, by gap {}, by layout {}, unplaced {} (orphan bundles); clear runs: before {}, after {}, split {}; layout: {layout}",
        a.photo_units, a.runs, a.by_window, a.by_gap, a.by_convention, a.unplaced, a.clear_before, a.clear_after, a.clear_mixed,
    );
}

/// `matchwise import-channel <export_dir> [--dry-run]`.
pub fn run_cli(config_path: Option<&Path>, export_dir: PathBuf, dry_run: bool) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("matchwise import-channel: could not start the runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let env = config::env_from_process();
        let loaded = config::load(config_path, &env);
        if let Some(issue) = loaded.errors().next() {
            eprintln!("matchwise import-channel: {}", issue.message);
            return 1;
        }
        let config = loaded.config;
        if let Err(error) = config::export_db_key_from_file(&config.server.data_dir, &env) {
            eprintln!("matchwise import-channel: {error}");
            return 1;
        }
        let manager = match crate::runtime::provision::open_and_seed(&config).await {
            Ok(manager) => manager,
            Err(error) => {
                eprintln!("matchwise import-channel: {error}");
                return 1;
            }
        };
        let result = import_channel_with(manager.pool(), &export_dir, dry_run, Some(config.intake.bundle_window_secs)).await;
        let _ = manager.cleanup().await;
        match result {
            Ok(report) => {
                print_report(&report);
                0
            }
            Err(error) => {
                eprintln!("matchwise import-channel: {error}");
                1
            }
        }
    })
}
