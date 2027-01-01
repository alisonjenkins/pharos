//! The visualiser's drawing, kept from song to song (B1610, V1630). Each song
//! mounts its own now-playing screen, and a canvas made with the screen meant
//! a new WebGL context, a shader compile on the main thread and an animation
//! starting over at every song change. The drawing lives here instead: a
//! screen claims it, its canvas moves into that screen, and it is let go only
//! when no screen has claimed it for [`KEEP_MS`].

// The TV's native half draws nothing: its page runs this loop (B1032).
#![cfg_attr(all(feature = "mobile", target_os = "android"), allow(dead_code))]

use std::cell::RefCell;

use super::listen::{report, Tap, CANVAS_ID, HOST_ID};
use super::platform;
use super::visualiser::{Analysis, Sound, Style};
use crate::render::{self, Fallback, Frame, Palette, Program, Surface};

const PREFERS_REDUCED_MOTION: &str = "(prefers-reduced-motion: reduce)";
/// How often the theme colours are re-read, so a theme change mid-song
/// retints without a style lookup every frame.
const PALETTE_REFRESH_MS: f64 = 1000.0;
/// How long a paused visualiser waits between looks for the song playing
/// again: a few looks a second rather than every frame (FR-706).
const IDLE_CHECK_MS: u32 = 200;
/// How long the picture moves on between two songs before it rests as a
/// paused one does.
const BETWEEN_SONGS_MS: f64 = 5000.0;
/// How long an unclaimed drawing keeps its GPU context for the next screen.
const KEEP_MS: u32 = 3000;

/// A value one holder uses at a time, handed on by the next one claiming it.
struct Keep<T> {
    value: Option<T>,
    holder: Option<u64>,
    last: u64,
}

impl<T> Keep<T> {
    const fn new() -> Self {
        Self {
            value: None,
            holder: None,
            last: 0,
        }
    }

    /// Hold the value from now on; an earlier holder no longer does.
    fn claim(&mut self) -> u64 {
        self.last += 1;
        self.holder = Some(self.last);
        self.last
    }

    /// The value, while `claim` is the one holding it.
    fn held(&mut self, claim: u64) -> Option<&mut T> {
        self.value.as_mut().filter(|_| self.holder == Some(claim))
    }

    /// Let go; false when another holder has already taken over.
    fn release(&mut self, claim: u64) -> bool {
        let held = self.holder == Some(claim);
        if held {
            self.holder = None;
        }
        held
    }

    /// The value, to be dropped, when nobody claimed it since `claim`.
    fn expire(&mut self, claim: u64) -> Option<T> {
        (self.holder.is_none() && self.last == claim)
            .then(|| self.value.take())
            .flatten()
    }
}

thread_local! {
    static DRAWING: RefCell<Keep<Drawing>> = const { RefCell::new(Keep::new()) };
}

/// A screen's hold on the drawing. Dropped with the screen, it leaves the
/// drawing for the next song's for a moment.
struct Claim(u64);

impl Claim {
    fn take() -> Self {
        Claim(DRAWING.with(|d| d.borrow_mut().claim()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let claim = self.0;
        if !DRAWING.with(|d| d.borrow_mut().release(claim)) {
            return;
        }
        platform::spawn_detached(async move {
            platform::sleep_ms(KEEP_MS).await;
            drop(DRAWING.with(|d| d.borrow_mut().expire(claim)));
        });
    }
}

/// What the loop does after looking at one frame.
enum Step {
    Drawn,
    Rest,
    /// Another screen has the drawing.
    Gone,
}

/// A surface and everything that makes its picture continuous.
struct Drawing {
    style: Style,
    surface: Box<dyn Surface>,
    started: f64,
    palette: Palette,
    palette_at: f64,
    analysis: Option<Analysis>,
    analysed_rate: f32,
    drawn_at: Option<f64>,
    /// When a song last sounded, or this screen claimed the drawing.
    sounded_at: f64,
}

impl Drawing {
    fn open(style: Style, program: Program, reduced_motion: bool) -> Result<Self, Fallback> {
        if !reduced_motion && !platform::new_canvas(HOST_ID, CANVAS_ID) {
            return Err(Fallback::NoCanvas);
        }
        let surface = render::open(CANVAS_ID, program, reduced_motion)?;
        let now = platform::now_ms();
        Ok(Self {
            style,
            surface,
            started: now,
            palette: platform::theme_palette(),
            palette_at: now,
            analysis: None,
            analysed_rate: 0.0,
            drawn_at: None,
            sounded_at: now,
        })
    }

    fn step(&mut self, tap: &Tap) -> Result<Step, Fallback> {
        // The screen it was in may have gone after this one claimed it.
        self.surface.place(HOST_ID);
        tap.refresh_hosted();
        let media_id = tap.media_id.get();
        let sound = match tap.on_host.get() {
            Some(true) => Sound::Playing,
            Some(false) => Sound::Paused,
            None => platform::media_sound(media_id),
        };
        let now = platform::now_ms();
        if sound == Sound::Playing {
            self.sounded_at = now;
        }
        if rests(
            self.drawn_at.is_some(),
            sound,
            now - self.sounded_at,
            self.surface.needs_frame(),
        ) {
            return Ok(Step::Rest);
        }
        if now - self.palette_at >= PALETTE_REFRESH_MS {
            self.palette = platform::theme_palette();
            self.palette_at = now;
        }
        tap.connect(media_id);
        match tap.tap.borrow_mut().as_mut() {
            Some(t) => {
                // A song at another rate puts each bin at another frequency.
                if (t.sample_rate() - self.analysed_rate).abs() > 1.0 {
                    self.analysed_rate = t.sample_rate();
                    self.analysis = None;
                }
                self.analysis
                    .get_or_insert_with(|| Analysis::new(t.bins(), self.analysed_rate))
                    .read(t.as_mut());
            }
            // The next song is not tapped yet: the last one's bars fall.
            None => {
                if let Some(a) = self.analysis.as_mut() {
                    a.quiet();
                }
            }
        }
        self.surface.draw(&Frame {
            time_s: Frame::clock(now, self.started),
            palette: self.palette,
            level: self.analysis.as_ref().map_or(0.0, Analysis::level),
            data: self.analysis.as_ref().map(Analysis::data),
        })?;
        self.drawn_at = Some(now);
        Ok(Step::Drawn)
    }
}

/// Whether there is nothing to draw: a frame is up, the surface needs none of
/// its own, and the song is paused or the next one is not coming.
fn rests(drawn: bool, sound: Sound, silent_ms: f64, needs_frame: bool) -> bool {
    let still = match sound {
        Sound::Playing => false,
        Sound::Paused => true,
        Sound::Between => silent_ms > BETWEEN_SONGS_MS,
    };
    drawn && still && !needs_frame
}

/// Draw `style` in this screen's host on every animation frame, carrying on
/// the last screen's drawing when it has the same style, until the caller
/// drops this future, another screen takes over or the surface fails. A
/// paused song keeps its last frame, so a headset spends no GPU time on a
/// still picture.
pub(super) async fn run(style: Style, program: Program, tap: &Tap) -> Result<(), Fallback> {
    let claim = Claim::take();
    let reduced_motion = platform::prefers(PREFERS_REDUCED_MOTION);
    let now = platform::now_ms();
    let carried = DRAWING.with(|d| {
        let mut keep = d.borrow_mut();
        keep.value = keep
            .value
            .take()
            .filter(|d| d.style == style && !reduced_motion);
        keep.value.as_mut().map(|d| {
            d.sounded_at = now;
            d.surface.enter(HOST_ID);
            d.drawn_at.map_or(0.0, |at| now - at)
        })
    });
    match carried {
        Some(gap_ms) => platform::info(&format!(
            "pharos: visualiser drawing=carried style={} gap_ms={gap_ms:.0}",
            style.label()
        )),
        None => {
            let drawing = Drawing::open(style, program, reduced_motion)?;
            platform::info(&format!(
                "pharos: visualiser drawing=new style={} took_ms={:.0}",
                style.label(),
                platform::now_ms() - now
            ));
            report(style, None);
            DRAWING.with(|d| d.borrow_mut().value = Some(drawing));
        }
    }
    loop {
        platform::animation_frame().await;
        let step = DRAWING.with(|d| match d.borrow_mut().held(claim.0) {
            Some(drawing) => drawing.step(tap),
            None => Ok(Step::Gone),
        });
        match step {
            Ok(Step::Drawn) => {}
            Ok(Step::Rest) => platform::sleep_ms(IDLE_CHECK_MS).await,
            Ok(Step::Gone) => return Ok(()),
            Err(f) => {
                drop(DRAWING.with(|d| d.borrow_mut().value.take()));
                return Err(f);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_visualiser_rests_once_its_frame_is_up() {
        assert!(rests(true, Sound::Paused, 0.0, false));
        assert!(
            !rests(false, Sound::Paused, 0.0, false),
            "the first frame is drawn"
        );
        assert!(
            !rests(true, Sound::Playing, 0.0, false),
            "a playing song draws"
        );
        assert!(
            !rests(true, Sound::Paused, 0.0, true),
            "a recovering surface draws"
        );
    }

    #[test]
    fn the_picture_moves_on_between_two_songs_but_not_for_ever() {
        assert!(!rests(true, Sound::Between, 1000.0, false));
        assert!(rests(true, Sound::Between, BETWEEN_SONGS_MS + 1.0, false));
    }

    #[test]
    fn the_next_screen_takes_the_drawing_over_from_the_last() {
        let mut keep = Keep::new();
        let first = keep.claim();
        keep.value = Some("drawing");
        let second = keep.claim();
        assert_eq!(keep.held(first), None);
        assert_eq!(keep.held(second), Some(&mut "drawing"));
        assert!(!keep.release(first), "the last screen goes after the claim");
        assert_eq!(keep.held(second), Some(&mut "drawing"));
    }

    #[test]
    fn an_unclaimed_drawing_is_let_go_and_a_claimed_one_is_not() {
        let mut keep = Keep::new();
        let first = keep.claim();
        keep.value = Some("drawing");
        assert!(keep.release(first));
        let second = keep.claim();
        assert_eq!(keep.expire(first), None, "claimed again in time");
        assert!(keep.release(second));
        assert_eq!(keep.expire(first), None, "a later claim has its own wait");
        assert_eq!(keep.expire(second), Some("drawing"));
    }
}
