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
use std::path::{Path, PathBuf};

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
    let trimmed = stem.trim();
    if trimmed.eq_ignore_ascii_case("trailer") || trimmed.eq_ignore_ascii_case("teaser") {
        return Some((ExtraKind::Trailer, ""));
    }
    // Split the name as written at its last separator, then compare the
    // word after it without case: offsets taken from a lowercased copy can
    // fall inside a character (or past one whose lowercase is longer).
    let at = stem.rfind(['-', '.', '_'])?;
    let (head, word) = (&stem[..at], &stem[at + 1..]);
    if head.trim().is_empty() {
        return None;
    }
    SUFFIXES
        .iter()
        .find(|(w, _)| word.eq_ignore_ascii_case(w))
        .map(|(_, kind)| (*kind, head.trim()))
}

/// A folder the classification reads could not be listed, so whether the
/// file is an extra is not known this pass. The caller keeps what it had
/// and tries again rather than storing "not an extra".
#[derive(Debug)]
pub struct Unclassified {
    pub folder: PathBuf,
    pub error: std::io::Error,
}

impl std::fmt::Display for Unclassified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "extras: {} could not be listed: {}",
            self.folder.display(),
            self.error
        )
    }
}

impl std::error::Error for Unclassified {}

/// Whether `dir` holds the film or show an extras folder in it belongs to:
/// a video of its own, a season folder or `tvshow.nfo`.
fn holds_a_title(dir: &Path, extras_dir: &Path) -> Result<bool, Unclassified> {
    let unlisted = |error| Unclassified {
        folder: dir.to_path_buf(),
        error,
    };
    for entry in std::fs::read_dir(dir).map_err(unlisted)? {
        let e = entry.map_err(unlisted)?;
        let p = e.path();
        if p == extras_dir {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_lowercase();
        let found = if p.is_dir() {
            crate::fs::looks_like_season_name(&name)
        } else {
            name == "tvshow.nfo"
                || p.extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| VIDEO_EXTENSIONS.contains(&x.to_ascii_lowercase().as_str()))
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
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

/// The folders above `path` the folder rule looks at: at most
/// [`FOLDER_DEPTH`], and only strictly below `library` (its root), so a
/// library root named `Shorts/`, or a folder above it, is never an extras
/// folder (V1607).
fn candidate_folders<'a>(
    path: &'a Path,
    library: Option<&'a Path>,
) -> impl Iterator<Item = &'a Path> {
    path.ancestors()
        .skip(1)
        .take(FOLDER_DEPTH)
        .take_while(move |dir| library.is_none_or(|root| dir.starts_with(root) && *dir != root))
}

/// Whether classifying `path` touches the disk, so a caller on an async
/// worker knows to move it to the blocking pool: an extras-named folder
/// above it is listed, and a kind suffix looks for the show folder its
/// owner may be (`tvshow.nfo`). A name with neither reads nothing.
pub fn reads_disk(path: &Path, library: Option<&Path>) -> bool {
    let suffixed = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(suffix_kind)
        .is_some();
    suffixed
        || candidate_folders(path, library).any(|dir| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .and_then(folder_kind)
                .is_some()
        })
}

/// What `path` is an extra of, or `None` when it is not one (V1607); an
/// error when a folder that decides it could not be listed. `library` is the
/// root of the library holding it, when known: nothing at or above it counts
/// as an extras folder.
pub fn classify_extra(
    path: &Path,
    library: Option<&Path>,
) -> Result<Option<ExtraOf>, Unclassified> {
    // Folder rule. The kind is the nearest extras-named folder's; the owner
    // is the folder above the whole run of extras-named folders it sits in
    // (`Film/Extras/Trailers/T.mkv` is `Film`'s trailer), so another extra
    // in a category folder never stands in for the film.
    let candidates: Vec<&Path> = candidate_folders(path, library).collect();
    let extras_named = |dir: &Path| {
        dir.file_name()
            .and_then(|n| n.to_str())
            .and_then(folder_kind)
    };
    for (i, dir) in candidates.iter().enumerate() {
        let Some(kind) = extras_named(dir) else {
            continue;
        };
        let mut top = *dir;
        for above in &candidates[i + 1..] {
            if extras_named(above).is_none() {
                break;
            }
            top = above;
        }
        let Some(parent) = top.parent() else {
            continue;
        };
        if !holds_a_title(parent, top)? {
            tracing::debug!(
                path = %path.display(),
                folder = %dir.display(),
                "scanner: extras-named folder holds no film or show above it; not an extra"
            );
            continue;
        }
        return Ok(Some(ExtraOf {
            kind,
            owner_folder: owner_of(path, parent),
            owner_stem: None,
        }));
    }
    Ok(suffix_extra(path))
}

/// The suffix rule: `Film-trailer.mkv`, or a file named just `trailer`.
fn suffix_extra(path: &Path) -> Option<ExtraOf> {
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

/// The title of a file the suffix rule makes an extra, from its stem: the
/// name before the suffix, or the kind's word for a file named only
/// `trailer`. `None` when the stem is no suffix extra's.
pub(crate) fn suffix_title(stem: &str) -> Option<String> {
    if crate::fs::episode_token_end(stem).is_some() {
        return None;
    }
    let (kind, head) = suffix_kind(stem)?;
    Some(if head.is_empty() {
        kind_word(kind).to_string()
    } else {
        head.to_string()
    })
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

    /// The classification of a file whose folders all list.
    fn classify_extra(p: &Path) -> Option<ExtraOf> {
        super::classify_extra(p, None).unwrap()
    }

    /// A category folder inside an extras folder belongs to the same film:
    /// another extra beside it never makes the extras folder an owner.
    #[test]
    fn a_nested_extras_folder_belongs_to_the_film() {
        let tmp = tempfile::tempdir().unwrap();
        let film = tmp.path().join("Film");
        touch(&film.join("Film.mkv"));
        touch(&film.join("Extras/Bloopers.mkv"));
        let nested = film.join("Extras/Trailers/T.mkv");
        touch(&nested);
        let got = classify_extra(&nested).unwrap();
        assert_eq!(
            got.kind,
            ExtraKind::Trailer,
            "the nearest folder names the kind"
        );
        assert_eq!(got.owner_folder, film.to_string_lossy(), "the film owns it");
        let direct = film.join("Trailers/T.mkv");
        touch(&direct);
        assert_eq!(
            classify_extra(&direct).unwrap().owner_folder,
            film.to_string_lossy()
        );
        let sibling = classify_extra(&film.join("Extras/Bloopers.mkv")).unwrap();
        assert_eq!(sibling.owner_folder, film.to_string_lossy());
    }

    /// A library root named like an extras folder, or any folder above the
    /// root, is never one, though a video sits beside it.
    #[test]
    fn the_folder_rule_stops_at_the_library_root() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let root = media.join("Shorts");
        let film = root.join("Film CD/Film CD.mkv");
        touch(&film);
        touch(&media.join("Feature.mkv"));
        assert!(
            super::classify_extra(&film, None).unwrap().is_some(),
            "unbounded, the root's name and the video above it make it a short"
        );
        assert_eq!(super::classify_extra(&film, Some(&root)).unwrap(), None);
        assert!(!reads_disk(&film, Some(&root)));
        // Below the root the rule still applies.
        let trailer = root.join("Film CD/Trailers/Zed.mkv");
        touch(&trailer);
        let got = super::classify_extra(&trailer, Some(&root))
            .unwrap()
            .unwrap();
        assert_eq!(got.kind, ExtraKind::Trailer);
        assert!(reads_disk(&trailer, Some(&root)));
        // A kind suffix looks for its owner's show folder on disk.
        assert!(reads_disk(
            &root.join("Film CD/Film CD-trailer.mkv"),
            Some(&root)
        ));
    }

    /// A name is split where it is written, so a non-ASCII stem neither
    /// panics nor loses its head to a lowercase of another length.
    #[test]
    fn suffixes_match_on_any_name() {
        assert_eq!(suffix_kind("千と千尋"), None);
        assert_eq!(suffix_kind("千と千尋.mkv"), None);
        assert_eq!(
            suffix_kind("千と千尋-trailer"),
            Some((ExtraKind::Trailer, "千と千尋"))
        );
        assert_eq!(suffix_kind("İ-trailer"), Some((ExtraKind::Trailer, "İ")));
        assert_eq!(
            suffix_kind("Film AB.FEATURETTE"),
            Some((ExtraKind::Featurette, "Film AB"))
        );
        assert_eq!(suffix_kind("-trailer"), None, "no name before it");
        assert_eq!(suffix_kind("Trailer"), Some((ExtraKind::Trailer, "")));
        assert_eq!(suffix_kind("Film-trailerish"), None);
    }

    /// A folder that cannot be listed is not "holds no title": the answer is
    /// unknown, and says which folder.
    #[test]
    fn an_unlisted_owner_folder_is_unclassified_not_negative() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("Film AB");
        let err = holds_a_title(&gone, &gone.join("Extras")).unwrap_err();
        assert_eq!(err.folder, gone);
        assert!(err.to_string().contains("Film AB"), "{err}");
    }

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
