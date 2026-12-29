//! The sign-in files the phone app keeps in its private files directory,
//! read here so the car uses the same sign-in. The app writes the token with
//! [`crate::token`]'s format: trimmed UTF-8, written to a temp file, fsynced
//! and renamed, mode 0600.

use std::path::{Path, PathBuf};

/// The device token, one line.
pub const TOKEN_FILE: &str = "device-token";
/// The server address, `https://host[:port]`.
pub const SERVER_FILE: &str = "server";
/// Left by a server change (spec 051 FR-901): the music cache holds the old
/// server's tracks, keyed by ids the new server may reuse, so it goes before
/// the cache opens.
pub const WIPE_AUDIO_FILE: &str = "wipe-audio-cache";

/// Left by a server change: the address screen shows at the next start, and
/// the build's own server, if any, is not used meanwhile.
pub const ASK_SERVER_FILE: &str = "ask-server";
/// Left by a server change: the old server's downloaded video goes before
/// the video store opens.
pub const WIPE_VIDEO_FILE: &str = "wipe-video";
/// A server change's commit record (CodeRabbit 5079662461): one file,
/// written whole and renamed into place, so a change is marked entirely or
/// not at all. [`settle_server_change`] turns it into the three markers
/// above before anything reads them.
pub const SERVER_CHANGE_FILE: &str = "server-change";
const SERVER_CHANGE_MARKERS: [&str; 3] = [WIPE_VIDEO_FILE, WIPE_AUDIO_FILE, ASK_SERVER_FILE];

/// Marks a server change: all or an error, and an error changes nothing
/// the next start acts on (ADR 0171).
pub fn commit_server_change(files_dir: &Path) -> std::io::Result<()> {
    let path = files_dir.join(SERVER_CHANGE_FILE);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, SERVER_CHANGE_MARKERS.join("\n"))?;
    std::fs::rename(&tmp, &path)
}

/// Turns a committed server change into its markers, then drops the
/// record. Idempotent: a start that stops half way does it again.
pub fn settle_server_change(files_dir: &Path) -> std::io::Result<()> {
    let record = files_dir.join(SERVER_CHANGE_FILE);
    if !record.exists() {
        return Ok(());
    }
    for name in SERVER_CHANGE_MARKERS {
        std::fs::write(files_dir.join(name), b"")?;
    }
    std::fs::remove_file(record)
}

/// Whether a server change asked for the address screen and none has been
/// given since.
pub fn ask_server_pending(files_dir: &Path) -> bool {
    files_dir.join(ASK_SERVER_FILE).exists() || files_dir.join(SERVER_CHANGE_FILE).exists()
}

/// The server to talk to: none while a server change waits for an address,
/// else the stored one, else the build's (CodeRabbit 5079671821: the build's
/// server must not get a device token meant for the chosen one; 5080808509:
/// nor the old address a crash left on file before the change removed it).
pub fn server_choice(files_dir: &Path, build: Option<&str>) -> Option<String> {
    if ask_server_pending(files_dir) {
        return None;
    }
    load_server(files_dir).or_else(|| build.map(|s| s.trim_end_matches('/').to_owned()))
}

/// Ends a server change once its address is stored: the record settles,
/// then the address marker goes, so [`server_choice`] answers the stored
/// address again. `Err` leaves the change pending (CodeRabbit 5080808532:
/// the address screen shows the cause rather than quietly coming back).
pub fn accept_server_choice(files_dir: &Path) -> std::io::Result<()> {
    settle_server_change(files_dir)?;
    match std::fs::remove_file(files_dir.join(ASK_SERVER_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Marks a server change on a start that has no server to talk to and none
/// pending: no address stored, and no server named by the build (CodeRabbit
/// 5081772492, 5081772499). An older build used a compiled-in server without
/// storing it, so a device upgraded to a build that names none may hold that
/// server's sign-in, video downloads and music cache with nothing saying
/// whose they are. Marked as a change, they go before either store opens,
/// and the device token goes when the first address is kept, exactly as
/// after a confirmed change. A fresh install is marked too: it has nothing
/// to remove, and the address screen it shows anyway ends the change.
/// `Ok(true)` when it marked one.
pub fn mark_unrecorded_server(files_dir: &Path, build: Option<&str>) -> std::io::Result<bool> {
    let named = build.is_some_and(|b| !b.trim().is_empty());
    if named || ask_server_pending(files_dir) || load_server(files_dir).is_some() {
        return Ok(false);
    }
    commit_server_change(files_dir)?;
    Ok(true)
}

/// What [`clear_marked`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Cleared {
    /// No server change marked `tree`.
    NotMarked,
    /// `tree` is gone (or was never there) and its marker with it.
    Removed,
}

/// Removes `tree` if a server change marked it (`marker`), then the marker:
/// the marker stays until the tree is gone (CodeRabbit 5079662451), so a
/// failed or interrupted removal is tried again at the next start. `Err`:
/// the tree is still there and the store over it must not open.
pub fn clear_marked(files_dir: &Path, marker: &str, tree: &Path) -> Result<Cleared, String> {
    settle_server_change(files_dir).map_err(|e| format!("server change record: {e}"))?;
    let marker = files_dir.join(marker);
    if !marker.exists() {
        return Ok(Cleared::NotMarked);
    }
    match std::fs::remove_dir_all(tree) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("removing {}: {e}", tree.display())),
    }
    match std::fs::remove_file(&marker) {
        Ok(()) => Ok(Cleared::Removed),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Cleared::Removed),
        Err(e) => Err(format!("marker {}: {e}", marker.display())),
    }
}

pub fn token_path(files_dir: &Path) -> PathBuf {
    files_dir.join(TOKEN_FILE)
}

/// The stored server address with trailing slashes removed. `None` when the
/// file is absent, unreadable, or not an `https://` address, so the caller
/// falls back to its default as the app does.
pub fn load_server(files_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(files_dir.join(SERVER_FILE)).ok()?;
    let s = raw.trim().trim_end_matches('/');
    (s.starts_with("https://") && s.len() > "https://".len()).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str) -> std::io::Result<PathBuf> {
        let d = std::env::temp_dir().join(format!("pharos-cred-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d)?;
        Ok(d)
    }

    /// CodeRabbit 5081772492 / 5081772499: a start with no address stored
    /// and none built in is a server change, marked once, so an older
    /// build's downloads go before the stores open; a stored address, a
    /// build's server or a change already pending marks nothing.
    #[test]
    fn a_start_with_no_recorded_server_is_marked_as_a_change() -> std::io::Result<()> {
        let d = dir("unrecorded")?;
        assert!(!mark_unrecorded_server(&d, Some("https://built.example"))?);
        assert!(!ask_server_pending(&d), "a build's server is recorded");
        assert!(mark_unrecorded_server(&d, None)?);
        assert!(ask_server_pending(&d));
        assert!(!mark_unrecorded_server(&d, Some(""))?, "marked once");
        // The stores' markers are there for the next open.
        let video = d.join("video");
        std::fs::create_dir_all(&video)?;
        assert_eq!(
            clear_marked(&d, WIPE_VIDEO_FILE, &video).map_err(std::io::Error::other)?,
            Cleared::Removed
        );
        assert!(!video.exists());
        accept_server_choice(&d)?;
        std::fs::write(d.join(SERVER_FILE), "https://chosen.example")?;
        assert!(
            !mark_unrecorded_server(&d, None)?,
            "a stored address is recorded"
        );
        Ok(())
    }

    #[test]
    fn the_server_file_is_trimmed_and_must_be_https() -> std::io::Result<()> {
        let d = dir("server")?;
        assert_eq!(load_server(&d), None, "absent");
        for (raw, want) in [
            (
                "https://pharos.example:8443/\n",
                Some("https://pharos.example:8443"),
            ),
            ("  https://h  ", Some("https://h")),
            ("http://h", None),
            ("https://", None),
            ("", None),
        ] {
            std::fs::write(d.join(SERVER_FILE), raw)?;
            assert_eq!(load_server(&d).as_deref(), want, "{raw:?}");
        }
        Ok(())
    }

    #[test]
    fn a_server_change_is_marked_whole_and_settles_into_its_markers() -> std::io::Result<()> {
        let d = dir("change")?;
        assert!(!ask_server_pending(&d));
        commit_server_change(&d)?;
        assert!(ask_server_pending(&d), "the record alone asks");
        for m in SERVER_CHANGE_MARKERS {
            assert!(!d.join(m).exists(), "{m} not written by the commit");
        }
        settle_server_change(&d)?;
        assert!(!d.join(SERVER_CHANGE_FILE).exists());
        for m in SERVER_CHANGE_MARKERS {
            assert!(d.join(m).exists(), "{m}");
        }
        settle_server_change(&d)?;
        Ok(())
    }

    /// A commit that cannot write its record leaves no marker. Disarm
    /// check (run once, went red): writing the markers one by one, as the
    /// app did, left `wipe-video` behind.
    #[test]
    fn a_change_that_cannot_be_recorded_marks_nothing() -> std::io::Result<()> {
        let d = dir("change-fails")?;
        std::fs::create_dir_all(d.join("server-change.tmp"))?;
        assert!(commit_server_change(&d).is_err());
        assert!(!ask_server_pending(&d));
        settle_server_change(&d)?;
        for m in SERVER_CHANGE_MARKERS {
            assert!(!d.join(m).exists(), "{m}");
        }
        Ok(())
    }

    /// While a change waits for an address, neither the build's server nor
    /// a stored one is used. Disarm checks (run once each, went red): with
    /// `server_choice` falling back to the build regardless, it answered the
    /// build's server; with the stored address read before the pending check,
    /// it answered the old address.
    #[test]
    fn a_pending_change_uses_no_server_until_one_is_accepted() -> std::io::Result<()> {
        let d = dir("choice")?;
        let build = Some("https://build.example/");
        assert_eq!(
            server_choice(&d, build).as_deref(),
            Some("https://build.example")
        );
        std::fs::write(d.join(SERVER_FILE), "https://old.example")?;
        commit_server_change(&d)?;
        // A crash before the old address went: it stays unused.
        assert_eq!(server_choice(&d, build), None);
        settle_server_change(&d)?;
        assert_eq!(server_choice(&d, build), None);
        std::fs::write(d.join(SERVER_FILE), "https://chosen.example")?;
        assert_eq!(server_choice(&d, build), None);
        accept_server_choice(&d)?;
        assert_eq!(
            server_choice(&d, build).as_deref(),
            Some("https://chosen.example")
        );
        Ok(())
    }

    /// An accept that cannot settle the record keeps the change pending.
    #[test]
    fn an_accept_that_cannot_settle_keeps_the_change_pending() -> std::io::Result<()> {
        let d = dir("accept")?;
        commit_server_change(&d)?;
        // A directory where a marker goes: writing the marker fails.
        std::fs::create_dir(d.join(WIPE_VIDEO_FILE))?;
        assert!(accept_server_choice(&d).is_err());
        assert!(ask_server_pending(&d));
        Ok(())
    }

    /// The marker outlives a removal that failed. Disarm check (run once,
    /// went red): removing the marker before the tree, as the app did, left
    /// the tree with no marker.
    #[test]
    fn a_marked_tree_keeps_its_marker_until_it_is_gone() -> std::io::Result<()> {
        let d = dir("clear")?;
        let tree = d.join("audio-cache");
        std::fs::create_dir_all(tree.join("x"))?;
        assert_eq!(
            clear_marked(&d, WIPE_AUDIO_FILE, &tree),
            Ok(Cleared::NotMarked)
        );
        assert!(tree.exists());
        commit_server_change(&d)?;
        // A file where the tree's parent should be makes the removal fail.
        let stuck = d.join("stuck");
        std::fs::write(&stuck, b"")?;
        let not_a_dir = stuck.join("tree");
        assert_eq!(
            clear_marked(&d, WIPE_AUDIO_FILE, &not_a_dir).map_err(|_| ()),
            Err(())
        );
        assert!(d.join(WIPE_AUDIO_FILE).exists(), "kept for the next try");
        assert_eq!(
            clear_marked(&d, WIPE_AUDIO_FILE, &tree),
            Ok(Cleared::Removed)
        );
        assert!(!tree.exists());
        assert!(!d.join(WIPE_AUDIO_FILE).exists());
        assert_eq!(
            clear_marked(&d, WIPE_VIDEO_FILE, &d.join("never-there")),
            Ok(Cleared::Removed)
        );
        Ok(())
    }

    #[test]
    fn a_token_the_app_wrote_loads_and_stays_private() -> Result<(), Box<dyn std::error::Error>> {
        let d = dir("token")?;
        let p = token_path(&d);
        assert_eq!(p.file_name().and_then(|n| n.to_str()), Some("device-token"));
        crate::token::store(&p, "tok-1")?;
        let mode = std::fs::metadata(&p)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::write(&p, "tok-2\n")?;
        assert_eq!(crate::token::load(&p)?.as_deref(), Some("tok-2"));
        Ok(())
    }
}
