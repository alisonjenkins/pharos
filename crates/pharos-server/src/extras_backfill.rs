//! FR-906 (ADR-0170) — marks the extras already in the library.
//!
//! The scanner classifies a file as an extra when it probes it (V1607), but
//! the incremental scan skips a file it has seen unchanged, and bumping the
//! probe version to reach those would re-probe every video over NFS. The
//! classification reads only the path (and, for an extras-named folder, the
//! folder above it), so this pass applies it to the stored rows instead:
//! once at start, on the background leader.

use crate::state::Stores;
use pharos_core::{MediaItem, MediaKind, MediaStore};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Let start-up settle before listing the whole library.
const WARMUP: Duration = Duration::from_secs(60);

/// What the pass did with one row. The labels are a dashboard contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Stored as an extra now.
    Marked,
    /// Stored as an extra that its path no longer makes one; left for the
    /// next full rescan, which works out what it is instead.
    Stale,
}

impl Verdict {
    pub const ALL: [Verdict; 2] = [Verdict::Marked, Verdict::Stale];

    pub const fn label(self) -> &'static str {
        match self {
            Verdict::Marked => "marked",
            Verdict::Stale => "stale",
        }
    }
}

/// The rows of `items` whose path makes them an extra the row does not say
/// it is, rewritten as that extra.
pub fn reclassify(items: &[MediaItem]) -> Vec<MediaItem> {
    let mut out = Vec::new();
    for item in items {
        if !matches!(item.kind, MediaKind::Movie | MediaKind::Episode) {
            continue;
        }
        let pharos_core::Origin::Local(_) = item.origin() else {
            continue;
        };
        let found = pharos_scanner::extras::classify_extra(&item.path);
        match (&found, &item.extra) {
            (Some(of), stored) if stored.as_ref() != Some(of) => {
                let title = pharos_scanner::extras::extra_title(&item.path, of)
                    .unwrap_or_else(|| item.title.clone());
                tracing::info!(
                    id = item.id,
                    extra = of.kind.as_str(),
                    owner = %of.owner_folder,
                    was = item.kind.as_str(),
                    verdict = Verdict::Marked.label(),
                    "extras backfill: row is an extra"
                );
                metrics::counter!("pharos_extras_backfill_total", "verdict" => Verdict::Marked.label())
                    .increment(1);
                out.push(MediaItem {
                    kind: MediaKind::Movie,
                    series: None,
                    title,
                    extra: Some(of.clone()),
                    ..item.clone()
                });
            }
            (None, Some(stored)) => {
                tracing::info!(
                    id = item.id,
                    extra = stored.kind.as_str(),
                    verdict = Verdict::Stale.label(),
                    "extras backfill: stored extra whose path no longer names one; a full rescan reclassifies it"
                );
                metrics::counter!("pharos_extras_backfill_total", "verdict" => Verdict::Stale.label())
                    .increment(1);
            }
            _ => {}
        }
    }
    out
}

pub fn spawn(stores: Stores, bg_leader: Arc<AtomicBool>) {
    tokio::spawn(async move {
        tokio::time::sleep(WARMUP).await;
        while !bg_leader.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let items = match stores.list().await {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!(error = %e, "extras backfill: item list failed");
                return;
            }
        };
        let changed = match tokio::task::spawn_blocking(move || reclassify(&items)).await {
            Ok(changed) => changed,
            Err(e) => {
                tracing::warn!(error = %e, "extras backfill: classify task failed");
                return;
            }
        };
        let n = changed.len();
        match stores.put_batch(&changed).await {
            Ok(()) => tracing::info!(marked = n, "extras backfill: done"),
            Err(e) => tracing::warn!(marked = n, error = %e, "extras backfill: write failed"),
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn verdict_labels_are_distinct_and_stable() {
        let labels: Vec<_> = Verdict::ALL.iter().map(|v| v.label()).collect();
        assert_eq!(labels, ["marked", "stale"]);
    }

    /// A show's extras stored as season-0 specials before FR-906 become
    /// extras; the episodes beside them stay as they are.
    #[test]
    fn stored_specials_in_an_extras_folder_become_extras() {
        let tmp = tempfile::tempdir().unwrap();
        let show = tmp.path().join("Show AZ");
        let ep = show.join("Season 1/Show AZ S01E01.mkv");
        let bonus = show.join("Extras/Bloopers.mkv");
        for p in [&ep, &bonus] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        let special = |id, path: &std::path::Path| MediaItem {
            id,
            path: path.to_path_buf(),
            title: "x".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "Show AZ".into(),
                season_number: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let items = [special(1, &ep), special(2, &bonus)];
        let changed = reclassify(&items);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].id, 2);
        assert_eq!(changed[0].kind, MediaKind::Movie);
        assert_eq!(changed[0].series, None);
        assert_eq!(changed[0].title, "Bloopers");
        assert_eq!(
            changed[0].extra.as_ref().unwrap().owner_folder,
            show.to_string_lossy()
        );
        // Run again over what it wrote: nothing left to do.
        assert!(reclassify(&changed).is_empty());
    }
}
