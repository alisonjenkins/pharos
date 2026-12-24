//! How plain subtitles look beside their size (spec 051 FR-301): text colour,
//! background and height. Kept on the device as the size is, drawn by every
//! path that draws plain text cues (the Rust renderer, the browser's own
//! `::cue`, the TV WebView), and never applied to a styled (ASS) track or an
//! image track, which keep their own look.

use std::cell::Cell;

use pharos_subs::SubtitleStyle;

/// Where each choice is kept; absent or unknown is the first choice.
pub const COLOUR_KEY: &str = "pharos.subtitles.colour";
pub const BACKGROUND_KEY: &str = "pharos.subtitles.background";
pub const HEIGHT_KEY: &str = "pharos.subtitles.height";

/// The text colour.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Colour {
    #[default]
    White,
    Yellow,
}

/// What sits behind the text.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    /// No box: the outline alone keeps the text readable.
    None,
    /// The translucent box subtitles had before FR-301.
    #[default]
    Shade,
    /// An opaque box.
    Solid,
}

/// How far above the bottom of the picture the text sits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Height {
    #[default]
    Normal,
    /// Clear of burned-in text or a TV's overscan at the bottom edge.
    Raised,
}

impl Colour {
    pub const ALL: [Colour; 2] = [Colour::White, Colour::Yellow];

    pub fn parse(stored: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|c| c.as_str() == stored.trim())
            .unwrap_or_default()
    }

    /// The stored value.
    pub fn as_str(self) -> &'static str {
        match self {
            Colour::White => "white",
            Colour::Yellow => "yellow",
        }
    }

    /// The `data-subtitle-colour` attribute on `<html>`: not the colour's
    /// name, since the stylesheet keeps colour words inside `:root`'s
    /// values (`theme::css` tests).
    pub fn attr(self) -> &'static str {
        match self {
            Colour::White => "plain",
            Colour::Yellow => "amber",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Colour::White => "White",
            Colour::Yellow => "Yellow",
        }
    }

    fn rgba(self) -> [u8; 4] {
        match self {
            Colour::White => [255, 255, 255, 255],
            // The yellow of broadcast captions; the CSS uses the same.
            Colour::Yellow => [255, 221, 0, 255],
        }
    }
}

impl Background {
    pub const ALL: [Background; 3] = [Background::None, Background::Shade, Background::Solid];

    pub fn parse(stored: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|b| b.as_str() == stored.trim())
            .unwrap_or_default()
    }

    /// The stored value and the `data-subtitle-background` attribute.
    pub fn as_str(self) -> &'static str {
        match self {
            Background::None => "none",
            Background::Shade => "shade",
            Background::Solid => "solid",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Background::None => "None",
            Background::Shade => "Shade",
            Background::Solid => "Solid",
        }
    }

    /// The box's alpha in the Rust renderer: the default style's shade, or
    /// none, or opaque.
    fn alpha(self) -> u8 {
        match self {
            Background::None => 0,
            Background::Shade => SubtitleStyle::default().backdrop[3],
            Background::Solid => 255,
        }
    }
}

/// The outline round plain text drawn with no box, as a share of its size:
/// about 3 px round Medium text on a 1080p picture.
const NONE_OUTLINE_EM: f32 = 0.06;

/// Lines a raised cue sits above where it would otherwise.
pub const RAISED_LINES: f64 = 2.0;
/// The Rust renderer's gap below a raised cue, as a share of the picture's
/// height: about two lines of Medium text above the normal gap.
const RAISED_BOTTOM_MARGIN: f32 = 0.16;

impl Height {
    pub const ALL: [Height; 2] = [Height::Normal, Height::Raised];

    pub fn parse(stored: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|h| h.as_str() == stored.trim())
            .unwrap_or_default()
    }

    /// The stored value and the `data-subtitle-height` attribute.
    pub fn as_str(self) -> &'static str {
        match self {
            Height::Normal => "normal",
            Height::Raised => "raised",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Height::Normal => "Normal",
            Height::Raised => "Raised",
        }
    }

    /// Extra lines a browser-drawn cue is lifted by.
    pub fn extra_lines(self) -> f64 {
        match self {
            Height::Normal => 0.0,
            Height::Raised => RAISED_LINES,
        }
    }
}

/// The three choices together.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SubtitleLook {
    pub colour: Colour,
    pub background: Background,
    pub height: Height,
}

impl SubtitleLook {
    /// `style` with this look's colour, box and gap; its size, font and
    /// padding are left as they are.
    pub fn apply(self, mut style: SubtitleStyle) -> SubtitleStyle {
        style.text = self.colour.rgba();
        style.backdrop[3] = self.background.alpha();
        // With no box, an outline keeps the text readable on a light
        // picture, as the browser's `::cue` halo does (CR 5048248085).
        if self.background == Background::None {
            style.outline_em = NONE_OUTLINE_EM;
        }
        if self.height == Height::Raised {
            style.bottom_margin = RAISED_BOTTOM_MARGIN;
        }
        style
    }

    /// The log line for a change, naming every value (ODD: the decision and
    /// its inputs, not a bare "changed").
    pub fn line(self) -> String {
        format!(
            "pharos: subtitle_look set colour={} background={} height={}",
            self.colour.as_str(),
            self.background.as_str(),
            self.height.as_str()
        )
    }
}

thread_local! {
    /// The look drawn now, for the renderers that read it per frame or per
    /// cue rather than from the page's attributes.
    static CURRENT: Cell<SubtitleLook> = const {
        Cell::new(SubtitleLook {
            colour: Colour::White,
            background: Background::Shade,
            height: Height::Normal,
        })
    };
}

/// The look drawn now.
pub fn current() -> SubtitleLook {
    CURRENT.with(Cell::get)
}

/// Draws `look` from now on; whether it differs from the one before.
pub fn set_current(look: SubtitleLook) -> bool {
    CURRENT.with(|c| c.replace(look)) != look
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_look_is_the_old_one() {
        let base = SubtitleStyle::default();
        assert_eq!(SubtitleLook::default().apply(base.clone()), base);
        assert_eq!(current(), SubtitleLook::default());
    }

    #[test]
    fn each_choice_changes_only_its_own_part_of_the_style() {
        let base = SubtitleStyle::default();
        let yellow = SubtitleLook {
            colour: Colour::Yellow,
            ..SubtitleLook::default()
        }
        .apply(base.clone());
        assert_eq!(yellow.text, [255, 221, 0, 255]);
        assert_eq!(yellow.backdrop, base.backdrop);
        assert_eq!(yellow.bottom_margin, base.bottom_margin);

        let none = SubtitleLook {
            background: Background::None,
            ..SubtitleLook::default()
        }
        .apply(base.clone());
        assert_eq!(none.backdrop[3], 0);
        assert!(none.outline_em > 0.0, "no box keeps an outline");
        assert_eq!(base.outline_em, 0.0);
        let solid = SubtitleLook {
            background: Background::Solid,
            ..SubtitleLook::default()
        }
        .apply(base.clone());
        assert_eq!(solid.backdrop, [0, 0, 0, 255]);
        assert_eq!(solid.text, base.text);

        let raised = SubtitleLook {
            height: Height::Raised,
            ..SubtitleLook::default()
        }
        .apply(base.clone());
        assert!(raised.bottom_margin > base.bottom_margin);
        assert_eq!(raised.size_scale, base.size_scale);
    }

    #[test]
    fn stored_values_round_trip_and_unknown_ones_are_the_default() {
        for c in Colour::ALL {
            assert_eq!(Colour::parse(c.as_str()), c);
        }
        for b in Background::ALL {
            assert_eq!(Background::parse(b.as_str()), b);
        }
        for h in Height::ALL {
            assert_eq!(Height::parse(h.as_str()), h);
        }
        assert_eq!(Colour::parse("magenta"), Colour::White);
        assert_eq!(Background::parse(""), Background::Shade);
        assert_eq!(Height::parse("Raised"), Height::Normal);
    }

    #[test]
    fn the_log_line_names_every_value() {
        let look = SubtitleLook {
            colour: Colour::Yellow,
            background: Background::Solid,
            height: Height::Raised,
        };
        assert_eq!(
            look.line(),
            "pharos: subtitle_look set colour=yellow background=solid height=raised"
        );
    }

    #[test]
    fn a_raised_cue_sits_higher_and_a_normal_one_does_not_move() {
        assert_eq!(Height::Normal.extra_lines(), 0.0);
        assert!(Height::Raised.extra_lines() >= 1.0);
    }

    #[test]
    fn set_current_says_whether_anything_changed() {
        let look = SubtitleLook {
            colour: Colour::Yellow,
            ..SubtitleLook::default()
        };
        assert!(set_current(look));
        assert!(!set_current(look));
        assert_eq!(current(), look);
        assert!(set_current(SubtitleLook::default()));
    }
}
