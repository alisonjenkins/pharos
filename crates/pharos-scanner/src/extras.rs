//! FR-906 (ADR-0170, V1607) — which videos are extras of a film or a show.
//!
//! Two rules, the ones Jellyfin, Kodi and Plex libraries already follow:
//!
//! - **Folder**: a video under a folder named for a kind of extra
//!   (`Trailers/`, `Featurettes/`, `Behind The Scenes/`, `Deleted Scenes/`,
//!   `Interviews/`, `Scenes/`, `Shorts/`, `Other/`, `Extras/`, `Bonus/`,
//!   `Special Features/`, `Show Extras/`) inside a film's or show's folder.
//!   The folder only counts when the folder above it holds the film or the
//!   show, so a library root named `Shorts/` keeps its films.
//! - **Suffix**: a name ending `-trailer`, `.featurette`, `_interview` and so
//!   on, or a file named just `trailer`, beside the film. A name carrying an
//!   episode number (`S01E02-interview`) stays an episode.
//!
//! The owner is a folder, not an id, so a file can be classified before its
//! film or show has a row.

use pharos_core::{ExtraKind, ExtraOf};
use std::path::Path;

/// How far above the file an extras folder may sit (`Film/Extras/Disc 1/x`).
const FOLDER_DEPTH: usize = 3;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "mov", "avi", "webm", "m4v", "mpg", "mpeg", "ts", "m2ts", "wmv",
];

/// The kind an extras folder's name names, compared without case.
fn folder_kind(name: &str) -> Option<ExtraKind> {
    let lower = name.trim().to_lowercase();
    let exact = match lower.as_str() {
        "trailers" | "trailer" => Some(ExtraKind::Trailer),
        "featurettes" | "featurette" => Some(ExtraKind::Featurette),
        "behind the scenes" | "behindthescenes" => Some(ExtraKind::BehindTheScenes),
        "deleted scenes" | "deletedscenes" => Some(ExtraKind::DeletedScene),
        "interviews" | "interview" => Some(ExtraKind::Interview),
        "scenes" => Some(ExtraKind::Scene),
        "shorts" => Some(ExtraKind::Short),
        "other" | "others" | "extras" | "extra" | "bonus" | "bonuses" => Some(ExtraKind::Other),
        _ => None,
    };
    exact.or_else(|| {
        let words: Vec<&str> = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        // `Show AZ Extras`, `Special Features`.
        let other = words
            .iter()
            .any(|w| matches!(*w, "extras" | "featurettes" | "bonus" | "bonuses"))
            || words.windows(2).any(|w| w == ["special", "features"]);
        other.then_some(ExtraKind::Other)
    })
}

/// The kind a name's suffix names, and the name before it.
fn suffix_kind(stem: &str) -> Option<(ExtraKind, &str)> {
    const SUFFIXES: &[(&str, ExtraKind)] = &[
        ("trailer", ExtraKind::Trailer),
        ("teaser", ExtraKind::Trailer),
        ("featurette", ExtraKind::Featurette),
        ("behindthescenes", ExtraKind::BehindTheScenes),
        ("deleted", ExtraKind::DeletedScene),
        ("deletedscene", ExtraKind::DeletedScene),
        ("interview", ExtraKind::Interview),
        ("scene", ExtraKind::Scene),
        ("short", ExtraKind::Short),
        ("other", ExtraKind::Other),
        ("extra", ExtraKind::Other),
    ];
    let lower = stem.to_lowercase();
    if matches!(lower.as_str(), "trailer" | "teaser") {
        return Some((ExtraKind::Trailer, ""));
    }
    SUFFIXES.iter().find_map(|(word, kind)| {
        let at = lower.len().checked_sub(word.len() + 1)?;
        let (head, tail) = lower.split_at(at);
        let sep = tail.chars().next()?;
        (matches!(sep, '-' | '.' | '_') && &tail[1..] == *word && !head.trim().is_empty())
            .then(|| (*kind, stem.get(..at).unwrap_or("").trim()))
    })
}

/// Whether `dir` holds the film or show an extras folder in it belongs to:
/// a video of its own, a season folder or `tvshow.nfo`.
fn holds_a_title(dir: &Path, extras_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        if p == extras_dir {
            return false;
        }
        let name = e.file_name().to_string_lossy().to_lowercase();
        if p.is_dir() {
            return crate::fs::looks_like_season_name(&name);
        }
        name == "tvshow.nfo"
            || p.extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| VIDEO_EXTENSIONS.contains(&x.to_ascii_lowercase().as_str()))
    })
}

/// The owner folder for an extra found in `dir`: a show's folder when `dir`
/// is one of its seasons or the show has `tvshow.nfo` above, else `dir`.
fn owner_of(file: &Path, dir: &Path) -> String {
    if let Some(show) = crate::fs::show_folder_of(file) {
        return show.to_string_lossy().into_owned();
    }
    let is_season = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(crate::fs::looks_like_season_name);
    let owner = match dir.parent() {
        Some(parent) if is_season => parent,
        _ => dir,
    };
    owner.to_string_lossy().into_owned()
}

/// What `path` is an extra of, or `None` when it is not one (V1607).
pub fn classify_extra(path: &Path) -> Option<ExtraOf> {
    // Folder rule.
    for dir in path.ancestors().skip(1).take(FOLDER_DEPTH) {
        let Some(kind) = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(folder_kind)
        else {
            continue;
        };
        let Some(parent) = dir.parent() else {
            continue;
        };
        if !holds_a_title(parent, dir) {
            tracing::debug!(
                path = %path.display(),
                folder = %dir.display(),
                "scanner: extras-named folder holds no film or show above it; not an extra"
            );
            continue;
        }
        return Some(ExtraOf {
            kind,
            owner_folder: owner_of(path, parent),
            owner_stem: None,
        });
    }
    // Suffix rule.
    let stem = path.file_stem()?.to_str()?;
    if crate::fs::episode_token_end(stem).is_some() {
        return None;
    }
    let (kind, head) = suffix_kind(stem)?;
    let dir = path.parent()?;
    Some(ExtraOf {
        kind,
        owner_folder: owner_of(path, dir),
        owner_stem: (!head.is_empty()).then(|| head.to_lowercase()),
    })
}

/// The title an extra is listed under: the name before its suffix, or the
/// kind's word for a file named only `trailer`.
pub fn extra_title(path: &Path, extra: &ExtraOf) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let head = suffix_kind(stem).map_or(stem, |(_, head)| head);
    if head.is_empty() {
        return Some(kind_word(extra.kind).to_string());
    }
    Some(head.to_string())
}

/// The English word for a kind, for a title when the file names nothing else.
pub fn kind_word(kind: ExtraKind) -> &'static str {
    match kind {
        ExtraKind::Trailer => "Trailer",
        ExtraKind::Featurette => "Featurette",
        ExtraKind::BehindTheScenes => "Behind the scenes",
        ExtraKind::DeletedScene => "Deleted scene",
        ExtraKind::Interview => "Interview",
        ExtraKind::Scene => "Scene",
        ExtraKind::Short => "Short",
        ExtraKind::Other => "Extra",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::fs;

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"").unwrap();
    }

    #[test]
    fn a_films_extras_folder_and_suffixes_are_extras() {
        let tmp = tempfile::tempdir().unwrap();
        let film = tmp.path().join("Films/Film AB (1999)");
        touch(&film.join("Film AB (1999).mkv"));
        let folder = film.join("Trailers/Teaser one.mkv");
        let deleted = film.join("Deleted Scenes/Cut opening.mp4");
        let suffix = film.join("Film AB (1999)-trailer.mkv");
        let named = film.join("Making of.featurette.mkv");
        let bare = film.join("trailer.mp4");
        for p in [&folder, &deleted, &suffix, &named, &bare] {
            touch(p);
        }
        let owner = film.to_string_lossy().into_owned();
        let got = |p: &Path| classify_extra(p).unwrap();

        assert_eq!(got(&folder).kind, ExtraKind::Trailer);
        assert_eq!(got(&folder).owner_folder, owner);
        assert_eq!(got(&deleted).kind, ExtraKind::DeletedScene);
        assert_eq!(got(&suffix).owner_stem.as_deref(), Some("film ab (1999)"));
        assert_eq!(got(&suffix).owner_folder, owner);
        assert_eq!(got(&named).kind, ExtraKind::Featurette);
        assert_eq!(extra_title(&named, &got(&named)).unwrap(), "Making of");
        assert_eq!(got(&bare).owner_stem, None);
        assert_eq!(extra_title(&bare, &got(&bare)).unwrap(), "Trailer");
        assert_eq!(classify_extra(&film.join("Film AB (1999).mkv")), None);
    }

    #[test]
    fn a_shows_extras_belong_to_the_show_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let show = tmp.path().join("TV/Show AZ");
        touch(&show.join("Season 1/Show AZ S01E01.mkv"));
        let top = show.join("Show AZ Extras/Bloopers.mp4");
        let in_season = show.join("Season 1/Featurettes/On set.mkv");
        touch(&top);
        touch(&in_season);
        let owner = show.to_string_lossy().into_owned();
        assert_eq!(classify_extra(&top).unwrap().owner_folder, owner);
        assert_eq!(classify_extra(&in_season).unwrap().owner_folder, owner);
        assert_eq!(
            classify_extra(&in_season).unwrap().kind,
            ExtraKind::Featurette
        );
    }

    #[test]
    fn episodes_and_a_library_named_like_extras_are_not_extras() {
        let tmp = tempfile::tempdir().unwrap();
        // A library root called Shorts holds films, not a film's extras.
        let short = tmp.path().join("Shorts/Film CD (2004)/Film CD (2004).mkv");
        touch(&short);
        assert_eq!(classify_extra(&short), None);
        // An episode whose title ends in a suffix word.
        let ep = tmp
            .path()
            .join("TV/Show AZ/Season 1/Show AZ S01E03-interview.mkv");
        touch(&ep);
        assert_eq!(classify_extra(&ep), None);
        // A space is no separator: `Film - The Interview` is a film.
        let film = tmp.path().join("Films/Film EF - The Interview.mkv");
        touch(&film);
        assert_eq!(classify_extra(&film), None);
    }

    #[test]
    fn kind_tokens_are_distinct_and_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for kind in ExtraKind::ALL {
            assert!(seen.insert(kind.as_str()), "{}", kind.as_str());
            assert_eq!(ExtraKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ExtraKind::parse("theme_song"), None);
    }
}
