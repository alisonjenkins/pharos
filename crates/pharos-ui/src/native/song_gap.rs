//! The silence between two songs of the queue (B1543, V1543).
//!
//! A song that ends hands over to the next; the time from the first song's
//! `ended` to the next one's first `playing` is the gap a listener hears.
//! Each hand-over is timed in phases (the next player mounting, its playback
//! negotiated, playing) so a long gap names the
//! phase it went on, and the report says which path made it: `cut` (the
//! next song only starts loading at the end) or `gapless` (it was ready and
//! waiting).

use pharos_client::api::{ClientEvent, ClientEventKind, ClientLevel, ItemRef};

/// A hand-over that has not reached `playing` this long after the end is
/// abandoned: the listener paused, or the next song failed.
pub const GIVE_UP_MS: f64 = 60_000.0;

/// A gap at or over this is a warning: a listener hears it as a pause.
pub const AUDIBLE_MS: u64 = 50;

/// How the next song was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// The next song's player is made once this one ends.
    Cut,
    /// The next song was negotiated and buffered before this one ended, and
    /// started on its end.
    Gapless,
}

impl Path {
    pub fn label(self) -> &'static str {
        match self {
            Path::Cut => "cut",
            Path::Gapless => "gapless",
        }
    }
}

/// One hand-over in flight, from `from`'s end to `to` playing.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    from: ItemRef,
    to: ItemRef,
    path: Path,
    ended_ms: f64,
    mounted_ms: Option<f64>,
    granted_ms: Option<f64>,
}

/// The finished hand-over.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub from: ItemRef,
    pub to: ItemRef,
    pub path: Path,
    /// From the end to `playing`.
    pub gap_ms: u64,
    /// From the end to each phase; `None` for a phase that came before the
    /// end (a gapless start) or was not seen.
    pub mount_ms: Option<u64>,
    pub grant_ms: Option<u64>,
}

fn since(from: f64, to: f64) -> u64 {
    // Never negative; lossless below 2^53 ms.
    (to - from).max(0.0).round() as u64
}

impl Probe {
    /// `from` ended at `now` and `to` plays next by `path`.
    pub fn ended(from: ItemRef, to: ItemRef, path: Path, now: f64) -> Self {
        Self {
            from,
            to,
            path,
            ended_ms: now,
            mounted_ms: None,
            granted_ms: None,
        }
    }

    fn mine(&self, id: ItemRef, now: f64) -> bool {
        id == self.to && now - self.ended_ms <= GIVE_UP_MS
    }

    /// A player mounted. Only the next song's first counts; another song's
    /// means the listener picked something else, so the hand-over is over
    /// (`false`: drop the probe).
    pub fn mounted(&mut self, id: ItemRef, now: f64) -> bool {
        if id != self.to {
            return false;
        }
        if self.mine(id, now) && self.mounted_ms.is_none() {
            self.mounted_ms = Some(now);
        }
        true
    }

    /// The next song's playback was negotiated.
    pub fn granted(&mut self, id: ItemRef, now: f64) {
        if self.mine(id, now) && self.granted_ms.is_none() {
            self.granted_ms = Some(now);
        }
    }

    /// The next song plays: the report, when `id` is the song this probe
    /// waits on and it is not stale.
    pub fn playing(&self, id: ItemRef, now: f64) -> Option<Report> {
        if !self.mine(id, now) {
            return None;
        }
        let phase = |at: Option<f64>| at.map(|t| since(self.ended_ms, t));
        Some(Report {
            from: self.from,
            to: self.to,
            path: self.path,
            gap_ms: since(self.ended_ms, now),
            mount_ms: phase(self.mounted_ms),
            grant_ms: phase(self.granted_ms),
        })
    }
}

impl Report {
    fn fields(&self) -> Vec<(&'static str, String)> {
        let ms = |v: Option<u64>| v.map_or_else(|| "none".to_owned(), |v| v.to_string());
        vec![
            ("type", "song_gap".to_owned()),
            ("path", self.path.label().to_owned()),
            ("from", self.from.to_string()),
            ("to", self.to.to_string()),
            ("gap_ms", self.gap_ms.to_string()),
            ("mount_ms", ms(self.mount_ms)),
            ("grant_ms", ms(self.grant_ms)),
        ]
    }

    /// The console line: `pharos: song gap key=value ...`.
    pub fn line(&self) -> String {
        let pairs: Vec<String> = self
            .fields()
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        format!("pharos: song gap {}", pairs.join(" "))
    }

    /// The telemetry event: a playback decision, a warning once audible.
    pub fn event(&self) -> ClientEvent {
        ClientEvent {
            kind: ClientEventKind::PlaybackDecision,
            level: if self.gap_ms >= AUDIBLE_MS {
                ClientLevel::Warn
            } else {
                ClientLevel::Info
            },
            route: String::new(),
            fields: self.fields(),
        }
    }
}

thread_local! {
    static PROBE: std::cell::RefCell<Option<Probe>> = const { std::cell::RefCell::new(None) };
}

/// Start timing the hand-over from `from` (ended now) to `to`. When this
/// replaces a hand-over still waiting for its song to play, which then goes
/// unreported, `log` gets the line saying so.
pub fn ended(from: ItemRef, to: ItemRef, path: Path, now: f64, log: impl FnOnce(&str)) {
    let replaced = PROBE.with_borrow_mut(|p| {
        let replaced = p
            .as_ref()
            .filter(|probe| now - probe.ended_ms <= GIVE_UP_MS)
            .map(|probe| {
                format!(
                    "pharos: song gap dropped from={} to={} reason=replaced",
                    probe.from, probe.to
                )
            });
        *p = Some(Probe::ended(from, to, path, now));
        replaced
    });
    if let Some(line) = replaced {
        log(&line);
    }
}

pub fn mounted(id: ItemRef, now: f64) {
    PROBE.with_borrow_mut(|p| {
        if p.as_mut().is_some_and(|probe| !probe.mounted(id, now)) {
            *p = None;
        }
    });
}

pub fn granted(id: ItemRef, now: f64) {
    PROBE.with_borrow_mut(|p| {
        if let Some(p) = p.as_mut() {
            p.granted(id, now);
        }
    });
}

/// Stop timing: the player closed, so nothing hands over.
pub fn cancel() {
    PROBE.with_borrow_mut(|p| *p = None);
}

/// `id` plays: the hand-over's report, once.
pub fn playing(id: ItemRef, now: f64) -> Option<Report> {
    PROBE.with_borrow_mut(|p| {
        let report = p.as_ref().and_then(|probe| probe.playing(id, now));
        if report.is_some() {
            *p = None;
        }
        report
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn id(n: u64) -> ItemRef {
        ItemRef::Real(n)
    }

    #[test]
    fn the_gap_runs_from_the_end_to_the_next_songs_playing() {
        let mut p = Probe::ended(id(1), id(2), Path::Cut, 1_000.0);
        p.mounted(id(2), 1_020.0);
        p.granted(id(2), 1_150.0);
        let r = p.playing(id(2), 1_340.0).expect("the next song played");
        assert_eq!(r.gap_ms, 340);
        assert_eq!(r.mount_ms, Some(20));
        assert_eq!(r.grant_ms, Some(150));
        assert_eq!(r.path, Path::Cut);
    }

    #[test]
    fn another_song_playing_is_not_this_hand_over() {
        let p = Probe::ended(id(1), id(2), Path::Cut, 0.0);
        assert_eq!(p.playing(id(3), 10.0), None, "the listener picked another");
        assert_eq!(p.playing(id(1), 10.0), None, "the ended song replayed");
    }

    #[test]
    fn a_hand_over_left_too_long_is_dropped() {
        let p = Probe::ended(id(1), id(2), Path::Cut, 0.0);
        assert_eq!(p.playing(id(2), GIVE_UP_MS + 1.0), None);
    }

    #[test]
    fn a_phase_seen_twice_keeps_its_first_time() {
        let mut p = Probe::ended(id(1), id(2), Path::Cut, 0.0);
        p.granted(id(2), 100.0);
        p.granted(id(2), 900.0);
        assert_eq!(
            p.playing(id(2), 1_000.0).and_then(|r| r.grant_ms),
            Some(100)
        );
    }

    #[test]
    fn a_gapless_start_reports_no_phase_after_the_end() {
        let p = Probe::ended(id(1), id(2), Path::Gapless, 5_000.0);
        let r = p.playing(id(2), 5_004.0).expect("played");
        assert_eq!((r.gap_ms, r.mount_ms, r.grant_ms), (4, None, None));
        assert!(r.line().contains("path=gapless"), "{}", r.line());
    }

    #[test]
    fn an_audible_gap_is_a_warning_and_a_seamless_one_is_not() {
        let at = |gap: f64| {
            Probe::ended(id(1), id(2), Path::Cut, 0.0)
                .playing(id(2), gap)
                .expect("played")
                .event()
        };
        let loud = at(AUDIBLE_MS as f64);
        assert_eq!(loud.kind, ClientEventKind::PlaybackDecision);
        assert_eq!(loud.level, ClientLevel::Warn);
        assert_eq!(at(10.0).level, ClientLevel::Info);
        assert!(loud
            .fields
            .iter()
            .any(|(k, v)| *k == "type" && v == "song_gap"));
    }

    #[test]
    fn another_song_mounting_ends_the_hand_over() {
        ended(id(1), id(2), Path::Cut, 0.0, |_| {});
        mounted(id(3), 5.0);
        assert!(
            playing(id(2), 900.0).is_none(),
            "2 picked by hand later is not the hand-over's"
        );
    }

    #[test]
    fn a_close_ends_the_hand_over() {
        ended(id(1), id(2), Path::Cut, 0.0, |_| {});
        let mut stage = crate::native::stage::Stage::default();
        stage.close();
        assert!(
            playing(id(2), 900.0).is_none(),
            "a play after a close is the listener's"
        );
    }

    #[test]
    fn a_new_hand_over_names_the_live_one_it_replaces() {
        let mut logged = Vec::new();
        cancel();
        ended(id(1), id(2), Path::Cut, 0.0, |l| logged.push(l.to_owned()));
        assert!(logged.is_empty(), "nothing was waiting");
        ended(id(2), id(3), Path::Cut, 100.0, |l| {
            logged.push(l.to_owned())
        });
        assert_eq!(
            logged,
            [format!(
                "pharos: song gap dropped from={} to={} reason=replaced",
                id(1),
                id(2)
            )],
            "the first never played, and the line logged names it"
        );
        ended(id(3), id(4), Path::Cut, 100.0 + GIVE_UP_MS + 1.0, |l| {
            logged.push(l.to_owned());
        });
        assert_eq!(logged.len(), 1, "one left too long was already given up");
        cancel();
    }

    #[test]
    fn the_report_is_given_once() {
        ended(id(1), id(2), Path::Cut, 0.0, |_| {});
        assert!(playing(id(2), 10.0).is_some());
        assert!(
            playing(id(2), 20.0).is_none(),
            "a later play is not a hand-over"
        );
    }
}
