//! FR-906 (ADR-0170) — marks the extras already in the library.
//!
//! The scanner classifies a file as an extra when it probes it (V1607), but
//! the incremental scan skips a file it has seen unchanged, and bumping the
//! probe version to reach those would re-probe every video over NFS. The
//! classification reads only the path (and, for an extras-named folder, the
//! folder above it), so this pass applies it to the stored rows instead:
//! once at start, on the background leader.

use crate::state::Stores;
use pharos_core::{ExtraOf, ListedRow, MediaId, MediaItem, MediaKind, MediaStore};
use pharos_scanner::course::CourseRoots;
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
    /// The row changed (moved, deleted, reclassified) after the pass listed
    /// it, so the newer write stands and nothing was written.
    Superseded,
    /// A folder that decides it could not be listed; left as it is.
    Unclassified,
}

impl Verdict {
    pub const ALL: [Verdict; 4] = [
        Verdict::Marked,
        Verdict::Stale,
        Verdict::Superseded,
        Verdict::Unclassified,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Verdict::Marked => "marked",
            Verdict::Stale => "stale",
            Verdict::Superseded => "superseded",
            Verdict::Unclassified => "unclassified",
        }
    }
}

fn count(verdict: Verdict) {
    metrics::counter!("pharos_extras_backfill_total", "verdict" => verdict.label()).increment(1);
}

/// A row to store as an extra: what its path made it when it was listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub id: MediaId,
    pub title: String,
    pub extra: ExtraOf,
    /// The row as listed (path, kind, classification, title): the write
    /// lands only while the row still holds all of them, so a scan's or a
    /// metadata refresh's newer write stands.
    pub was: ListedRow,
}

/// The rows of `items` whose path makes them an extra the row does not say
/// it is. `courses` holds every library root (the Books ones flagged): a
/// course lesson is never an extra, as the scanner never makes one, and no
/// folder at or above a library root counts as an extras folder (V1607).
pub fn reclassify(items: &[MediaItem], courses: &CourseRoots) -> Vec<Mark> {
    let mut out = Vec::new();
    for item in items {
        if !matches!(item.kind, MediaKind::Movie | MediaKind::Episode) {
            continue;
        }
        let pharos_core::Origin::Local(_) = item.origin() else {
            continue;
        };
        if pharos_scanner::course::lesson(&item.path, courses).is_some() {
            continue;
        }
        // Bounded by the library holding it, as the scanner bounds it.
        let found = match pharos_scanner::extras::classify_extra(
            &item.path,
            courses.library_of(&item.path),
        ) {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(
                    id = item.id,
                    folder = %e.folder.display(),
                    error = %e.error,
                    verdict = Verdict::Unclassified.label(),
                    "extras backfill: whether the row is an extra is not known; left as it is"
                );
                count(Verdict::Unclassified);
                continue;
            }
        };
        match (&found, &item.extra) {
            (Some(of), stored) if stored.as_ref() != Some(of) => {
                let title = pharos_scanner::extras::extra_title(&item.path, of)
                    .unwrap_or_else(|| item.title.clone());
                out.push(Mark {
                    id: item.id,
                    title,
                    extra: of.clone(),
                    was: ListedRow::of(item),
                });
            }
            (None, Some(stored)) => {
                tracing::info!(
                    id = item.id,
                    extra = stored.kind.as_str(),
                    verdict = Verdict::Stale.label(),
                    "extras backfill: stored extra whose path no longer names one; a full rescan reclassifies it"
                );
                count(Verdict::Stale);
            }
            _ => {}
        }
    }
    out
}

/// Writes each mark with the store's guarded update, so a row a scan wrote
/// after the listing keeps that write. Returns how many rows changed.
///
/// The listing may be minutes old by now, and a scan that confirms what a
/// row already says (its file back where it was) changes none of the listed
/// columns. So each mark reads the row's scan stamp, then classifies the
/// path again: a mark the disk no longer agrees with is superseded, and the
/// write requires the stamp it read, so a scan that sees the row after this
/// read wins.
pub async fn apply<S: MediaStore>(
    store: &S,
    marks: &[Mark],
    courses: &CourseRoots,
) -> Result<usize, pharos_core::DomainError> {
    let mut marked = 0;
    for m in marks {
        let verdict = match store.scan_state(m.id).await? {
            None => Verdict::Superseded,
            Some(state) => {
                let (path, courses) = (m.was.path.clone(), courses.clone());
                let now = tokio::task::spawn_blocking(move || {
                    pharos_scanner::extras::classify_extra(&path, courses.library_of(&path))
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();
                let was = m.was.clone().with_seen(&state);
                if now.as_ref() == Some(&m.extra)
                    && store.mark_extra(m.id, &was, &m.title, &m.extra).await?
                {
                    marked += 1;
                    Verdict::Marked
                } else {
                    Verdict::Superseded
                }
            }
        };
        tracing::info!(
            id = m.id,
            extra = m.extra.kind.as_str(),
            owner = %m.extra.owner_folder,
            was = m.was.kind.as_str(),
            verdict = verdict.label(),
            "extras backfill: row is an extra"
        );
        count(verdict);
    }
    Ok(marked)
}

pub fn spawn(stores: Stores, bg_leader: Arc<AtomicBool>, courses: CourseRoots) {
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
        let roots = courses.clone();
        let marks = match tokio::task::spawn_blocking(move || reclassify(&items, &roots)).await {
            Ok(marks) => marks,
            Err(e) => {
                tracing::warn!(error = %e, "extras backfill: classify task failed");
                return;
            }
        };
        let n = marks.len();
        match apply(&stores, &marks, &courses).await {
            Ok(marked) => tracing::info!(found = n, marked, "extras backfill: done"),
            Err(e) => tracing::warn!(found = n, error = %e, "extras backfill: write failed"),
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
        assert_eq!(labels, ["marked", "stale", "superseded", "unclassified"]);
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
        let marks = reclassify(&items, &CourseRoots::default());
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].id, 2);
        assert_eq!(marks[0].was.path, bonus);
        assert_eq!(marks[0].title, "Bloopers");
        assert_eq!(marks[0].extra.owner_folder, show.to_string_lossy());
        // A row already stored as that extra: nothing left to do.
        let stored = MediaItem {
            kind: MediaKind::Movie,
            series: None,
            extra: Some(marks[0].extra.clone()),
            ..special(2, &bonus)
        };
        assert!(reclassify(&[stored], &CourseRoots::default()).is_empty());
    }

    /// A mark whose path the disk no longer makes that extra (the film
    /// beside it gone again, and a scan since confirming the row as it was)
    /// is superseded, not published from the old listing.
    #[tokio::test]
    async fn a_mark_the_disk_no_longer_agrees_with_is_superseded() {
        let tmp = tempfile::tempdir().unwrap();
        let film = tmp.path().join("Film AB/Film AB.mkv");
        let zed = tmp.path().join("Film AB/Trailers/Zed.mkv");
        for p in [&film, &zed] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        let stores = crate::state::Stores::connect("sqlite::memory:")
            .await
            .unwrap();
        let row = MediaItem {
            id: 7,
            path: zed.clone(),
            title: "Zed".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        };
        stores.put(row.clone()).await.unwrap();
        stores.mark_seen(7, 1, 1_700_000_000, 0).await.unwrap();
        let marks = reclassify(std::slice::from_ref(&row), &CourseRoots::default());
        assert_eq!(marks.len(), 1, "with the film beside it, a trailer");

        // The film goes again, and a scan confirms the row as it was.
        std::fs::remove_file(&film).unwrap();
        stores.mark_seen(7, 2, 1_700_000_000, 0).await.unwrap();
        let marked = apply(&stores, &marks, &CourseRoots::default())
            .await
            .unwrap();
        assert_eq!(marked, 0, "superseded");
        assert_eq!(stores.get(7).await.unwrap().extra, None, "not published");

        // With the film back, the same mark lands.
        std::fs::write(&film, b"").unwrap();
        let marks = reclassify(std::slice::from_ref(&row), &CourseRoots::default());
        let marked = apply(&stores, &marks, &CourseRoots::default())
            .await
            .unwrap();
        assert_eq!(marked, 1);
        assert!(stores.get(7).await.unwrap().extra.is_some());
    }

    /// A course lesson is never an extra, whatever its name says.
    #[test]
    fn a_course_lesson_is_not_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let books = tmp.path().join("Books");
        let lesson = books.join("Course AB/01-trailer.mp4");
        std::fs::create_dir_all(lesson.parent().unwrap()).unwrap();
        std::fs::write(&lesson, b"").unwrap();
        let item = MediaItem {
            id: 1,
            path: lesson.clone(),
            title: "x".into(),
            kind: MediaKind::Episode,
            ..Default::default()
        };
        let courses = CourseRoots::new([(books, true)]);
        assert!(reclassify(std::slice::from_ref(&item), &courses).is_empty());
        assert_eq!(
            reclassify(&[item], &CourseRoots::default()).len(),
            1,
            "outside a Books root the same name is a trailer"
        );
    }

    /// A library whose root is named like an extras folder holds films, not
    /// shorts: the folder rule stops at the root, as in the scanner.
    #[test]
    fn a_library_root_named_like_an_extras_folder_is_not_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Shorts");
        let film = root.join("Film CD/Film CD.mkv");
        std::fs::create_dir_all(film.parent().unwrap()).unwrap();
        std::fs::write(&film, b"").unwrap();
        std::fs::write(tmp.path().join("Feature.mkv"), b"").unwrap();
        let item = MediaItem {
            id: 1,
            path: film,
            title: "x".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        };
        let libraries = CourseRoots::new([(root, false)]);
        assert!(reclassify(std::slice::from_ref(&item), &libraries).is_empty());
        assert_eq!(
            reclassify(&[item], &CourseRoots::default()).len(),
            1,
            "unbounded, the root's name makes it a short"
        );
    }
}
