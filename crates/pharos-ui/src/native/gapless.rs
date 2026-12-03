//! Gapless songs (ADR 0161, B1544, V1544).
//!
//! A queued song used to hand over only once it ended: the next song's
//! player then mounted, negotiated its playback and loaded its file while
//! nothing played. Now, near the end of a song, the next one is mounted
//! ahead in a hidden stage slot ([`super::stage::Next`]), negotiated and
//! loaded paused, and started the moment the playing one ends.
//!
//! This module holds the rules: when a song may hand over this way, and when
//! the song after it is mounted or let go.

/// How long before a song's end the next one mounts. It covers negotiating
/// the next song's playback and loading the start of its file on a slow
/// connection, and is short so only one song at a time sits loaded beside
/// the playing one, and only briefly (RAM is scarce on a TV).
pub const PREPARE_AHEAD_MS: u64 = 8_000;

/// A playhead this far from the end (a seek back) lets the mounted song go,
/// so it does not stay loaded for the rest of a long song. Well past
/// [`PREPARE_AHEAD_MS`], so a song is not mounted and let go over and over
/// near the boundary.
pub const DROP_BEFORE_MS: u64 = 20_000;

/// Why a song does not hand over gaplessly. The song then ends and the next
/// one loads after it, as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A video or an audiobook part played outside the music queue.
    NotQueuedSong,
    /// A crossfade is chosen: the two songs overlap instead.
    Crossfade,
    /// A SyncPlay group decides what plays and when.
    Group,
    /// The phone's own player plays the song and hands over itself.
    HostPlayer,
    /// The sleep timer stops at the end of this song.
    SleepTimer,
}

impl Refusal {
    /// The `reason` in `pharos: gapless skipped`: stable, for queries.
    pub fn label(self) -> &'static str {
        match self {
            Refusal::NotQueuedSong => "not_queued_song",
            Refusal::Crossfade => "crossfade",
            Refusal::Group => "group",
            Refusal::HostPlayer => "host_player",
            Refusal::SleepTimer => "sleep_timer",
        }
    }
}

/// What the player knows about the playing song when deciding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Context {
    /// A song that plays from the music queue.
    pub queued_song: bool,
    pub crossfade: bool,
    pub grouped: bool,
    /// The phone's own player plays it.
    pub host: bool,
    pub sleep_timer: bool,
}

/// Why this song does not hand over gaplessly, or `None` when it may.
pub fn refusal(c: Context) -> Option<Refusal> {
    if !c.queued_song {
        Some(Refusal::NotQueuedSong)
    } else if c.grouped {
        Some(Refusal::Group)
    } else if c.host {
        Some(Refusal::HostPlayer)
    } else if c.crossfade {
        Some(Refusal::Crossfade)
    } else if c.sleep_timer {
        Some(Refusal::SleepTimer)
    } else {
        None
    }
}

/// Where the playhead is against the end, for the song after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// The length is not known yet.
    Unknown,
    /// Within [`PREPARE_AHEAD_MS`] of the end: mount the next song.
    Ahead,
    /// Between the two: leave a mounted song be.
    Near,
    /// [`DROP_BEFORE_MS`] or more from the end: let a mounted song go.
    Far,
}

pub fn window(position_ms: u64, duration_ms: u64) -> Window {
    if duration_ms == 0 {
        return Window::Unknown;
    }
    let left = duration_ms.saturating_sub(position_ms);
    if left <= PREPARE_AHEAD_MS {
        Window::Ahead
    } else if left >= DROP_BEFORE_MS {
        Window::Far
    } else {
        Window::Near
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song() -> Context {
        Context {
            queued_song: true,
            ..Context::default()
        }
    }

    #[test]
    fn a_queued_song_with_nothing_in_the_way_hands_over_gaplessly() {
        assert_eq!(refusal(song()), None);
    }

    #[test]
    fn each_refusal_names_what_is_in_the_way() {
        let cases = [
            (Context::default(), Refusal::NotQueuedSong),
            (
                Context {
                    crossfade: true,
                    ..song()
                },
                Refusal::Crossfade,
            ),
            (
                Context {
                    grouped: true,
                    ..song()
                },
                Refusal::Group,
            ),
            (
                Context {
                    host: true,
                    ..song()
                },
                Refusal::HostPlayer,
            ),
            (
                Context {
                    sleep_timer: true,
                    ..song()
                },
                Refusal::SleepTimer,
            ),
        ];
        for (c, want) in cases {
            assert_eq!(refusal(c), Some(want), "{c:?}");
        }
    }

    #[test]
    fn refusal_labels_are_distinct() {
        let all = [
            Refusal::NotQueuedSong,
            Refusal::Crossfade,
            Refusal::Group,
            Refusal::HostPlayer,
            Refusal::SleepTimer,
        ];
        let labels: std::collections::BTreeSet<_> = all.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), all.len());
    }

    #[test]
    fn the_next_song_mounts_only_near_the_end() {
        let d = 180_000;
        assert_eq!(window(0, d), Window::Far);
        assert_eq!(window(d - DROP_BEFORE_MS, d), Window::Far);
        assert_eq!(window(d - DROP_BEFORE_MS + 1, d), Window::Near);
        assert_eq!(window(d - PREPARE_AHEAD_MS - 1, d), Window::Near);
        assert_eq!(window(d - PREPARE_AHEAD_MS, d), Window::Ahead);
        assert_eq!(window(d, d), Window::Ahead);
        assert_eq!(window(d + 50, d), Window::Ahead, "a clock past the end");
    }

    #[test]
    fn a_song_shorter_than_the_lead_mounts_the_next_at_once() {
        assert_eq!(window(0, PREPARE_AHEAD_MS / 2), Window::Ahead);
    }

    #[test]
    fn an_unknown_length_mounts_nothing() {
        assert_eq!(window(5_000, 0), Window::Unknown);
    }
}
