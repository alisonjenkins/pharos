//! FR-027: a stored correction applied to a subtitle file as it is served.
//! The file's text is rewritten in place, timing lines only, so styling,
//! positioning and cue text pass through untouched.

/// A track's correction: `video = sub * ratio + offset`, the offset taken per
/// piece. A cue at subtitle time `t` takes the last piece with
/// `from_ms <= t`, and a cue before the first piece takes the first piece, so
/// sign and song cues the timing search left out move with the lines around
/// them.
#[derive(Clone, Debug, PartialEq)]
pub struct Correction {
    ratio: f64,
    /// `(from_ms, offset_ms)`, sorted by `from_ms`, never empty.
    pieces: Vec<(i64, i64)>,
}

/// The subtitle format a body was sniffed as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Srt,
    Vtt,
    Ass,
}

impl Correction {
    /// `None` for no pieces, a ratio that is not finite and positive, or a
    /// correction that moves nothing.
    pub fn new(ratio: f64, mut pieces: Vec<(i64, i64)>) -> Option<Self> {
        if pieces.is_empty() || !ratio.is_finite() || ratio <= 0.0 {
            return None;
        }
        pieces.sort_by_key(|p| p.0);
        let moves = (ratio - 1.0).abs() > 1e-9 || pieces.iter().any(|p| p.1 != 0);
        moves.then_some(Self { ratio, pieces })
    }

    pub fn pieces(&self) -> &[(i64, i64)] {
        &self.pieces
    }

    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// The offset of the piece a cue starting at subtitle time `start` is in.
    fn offset_at(&self, start: i64) -> i64 {
        let first = self.pieces[0].1;
        self.pieces
            .iter()
            .take_while(|p| p.0 <= start)
            .last()
            .map_or(first, |p| p.1)
    }

    /// A cue's video times; both ends take the piece of its start, so a cue
    /// keeps its length (times its ratio). Never before zero.
    pub fn cue(&self, start: i64, end: i64) -> (i64, i64) {
        let off = self.offset_at(start);
        let at = |t: i64| {
            ((t as f64 * self.ratio).round() as i64)
                .saturating_add(off)
                .max(0)
        };
        (at(start), at(end))
    }

    /// Rewrites a subtitle file's timings. A body that is not UTF-8 comes
    /// back as it was, with its format `None`.
    pub fn apply(&self, body: &[u8]) -> (Vec<u8>, Option<Format>) {
        let Ok(text) = std::str::from_utf8(body) else {
            return (body.to_vec(), None);
        };
        let format = sniff(text);
        let out = match format {
            Format::Ass => self.ass(text),
            Format::Srt | Format::Vtt => self.arrows(text, format),
        };
        (out.into_bytes(), Some(format))
    }

    /// SRT and WebVTT: the `start --> end[ settings]` line of each block
    /// (blocks are separated by blank lines). Only a block's first such line
    /// is timing; a payload line that looks like one is text.
    fn arrows(&self, text: &str, format: Format) -> String {
        let sep = if format == Format::Srt { ',' } else { '.' };
        let mut timed = false;
        map_lines(text, |line| {
            if line.trim().is_empty() {
                timed = false;
                return None;
            }
            if timed {
                return None;
            }
            let (left, right) = line.split_once("-->")?;
            let right = right.trim_start();
            let (end_tok, rest) = right
                .find(char::is_whitespace)
                .map_or((right, ""), |i| right.split_at(i));
            let start = parse_clock(left.trim())?;
            let end = parse_clock(end_tok)?;
            let (s, e) = self.cue(start, end);
            timed = true;
            Some(format!("{} --> {}{rest}", clock(s, sep), clock(e, sep)))
        })
    }

    /// ASS / SSA: the Start and End fields of `Dialogue:` lines, found by the
    /// `[Events]` section's `Format:` line.
    fn ass(&self, text: &str) -> String {
        let mut fields: Option<(usize, usize, usize)> = None;
        let mut in_events = false;
        map_lines(text, |line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with('[') {
                in_events = trimmed.to_ascii_lowercase().starts_with("[events]");
                return None;
            }
            if !in_events {
                return None;
            }
            if let Some(spec) = strip_prefix_ci(trimmed, "format:") {
                let names: Vec<String> = spec
                    .split(',')
                    .map(|n| n.trim().to_ascii_lowercase())
                    .collect();
                let at = |n: &str| names.iter().position(|x| x == n);
                fields = at("start").zip(at("end")).map(|(s, e)| (s, e, names.len()));
                return None;
            }
            let rest = strip_prefix_ci(trimmed, "dialogue:")?;
            let (s_at, e_at, n) = fields.unwrap_or((1, 2, 10));
            let lead = &rest[..rest.len() - rest.trim_start().len()];
            let mut parts: Vec<&str> = rest.trim_start().splitn(n, ',').collect();
            let start = parse_clock(parts.get(s_at)?.trim())?;
            let end = parse_clock(parts.get(e_at)?.trim())?;
            let (s, e) = self.cue(start, end);
            let (s, e) = (ass_clock(s), ass_clock(e));
            parts[s_at] = &s;
            parts[e_at] = &e;
            let indent = &line[..line.len() - trimmed.len()];
            let tag = &trimmed[..trimmed.len() - rest.len()];
            Some(format!("{indent}{tag}{lead}{}", parts.join(",")))
        })
    }
}

/// WebVTT by its header; ASS when its first line is a section header
/// (`[Script Info]`, `[Events]`, ...) and an `[Events]` section exists as a
/// line of its own; else SRT, whose first line is a cue number. Text that
/// merely mentions `[Events]` inside a cue is not ASS.
pub fn sniff(text: &str) -> Format {
    let head = text.trim_start_matches('\u{feff}').trim_start();
    let sectioned = head.starts_with('[');
    let events = text
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("[events]"));
    if head.starts_with("WEBVTT") {
        Format::Vtt
    } else if sectioned && events {
        Format::Ass
    } else {
        Format::Srt
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Applies `f` to each line, keeping line endings (`\n` or `\r\n`); a line
/// `f` returns `None` for passes through as it was.
fn map_lines(text: &str, mut f: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    for chunk in text.split_inclusive('\n') {
        let body = chunk.trim_end_matches(['\n', '\r']);
        let ending = &chunk[body.len()..];
        match f(body) {
            Some(new) => out.push_str(&new),
            None => out.push_str(body),
        }
        out.push_str(ending);
    }
    out
}

/// `[h:]mm:ss[.,]fraction`, as SRT, WebVTT and ASS write it; milliseconds.
fn parse_clock(s: &str) -> Option<i64> {
    let (whole, frac) = match s.find([',', '.']) {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    };
    let mut secs: i64 = 0;
    let parts: Vec<&str> = whole.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    for p in &parts {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        secs = secs.checked_mul(60)?.checked_add(p.parse::<i64>().ok()?)?;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 100,
        2 => frac.parse::<i64>().ok()? * 10,
        _ => frac.get(..3)?.parse::<i64>().ok()?,
    };
    secs.checked_mul(1000)?.checked_add(ms)
}

/// `hh:mm:ss<sep>mmm`.
fn clock(ms: i64, sep: char) -> String {
    let (h, m, s, f) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    format!("{h:02}:{m:02}:{s:02}{sep}{f:03}")
}

/// `h:mm:ss.cc`, rounded to the centisecond.
fn ass_clock(ms: i64) -> String {
    let cs = (ms + 5) / 10;
    let (h, m, s, c) = (cs / 360_000, cs / 6_000 % 60, cs / 100 % 60, cs % 100);
    format!("{h}:{m:02}:{s:02}.{c:02}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn two_pieces() -> Correction {
        // The cold open 2 s early, the episode from 60 s 92.4 s early.
        Correction::new(1.0, vec![(60_000, 92_400), (0, 2_000)]).unwrap()
    }

    #[test]
    fn a_cue_takes_the_piece_its_start_is_in() {
        let c = two_pieces();
        assert_eq!(c.cue(1_000, 3_000), (3_000, 5_000));
        assert_eq!(c.cue(59_999, 61_000), (61_999, 63_000), "end follows start");
        assert_eq!(c.cue(60_000, 61_000), (152_400, 153_400));
        let late = Correction::new(1.0, vec![(10_000, -5_000), (20_000, 1_000)]).unwrap();
        assert_eq!(
            late.cue(2_000, 3_000),
            (0, 0),
            "first piece, never negative"
        );
        let slow = Correction::new(25.0 / 23.976, vec![(0, 0)]).unwrap();
        assert_eq!(slow.cue(1_000_000, 1_001_000).0, 1_042_709);
    }

    #[test]
    fn nothing_to_move_is_no_correction() {
        assert_eq!(Correction::new(1.0, vec![]), None);
        assert_eq!(Correction::new(1.0, vec![(0, 0), (5_000, 0)]), None);
        assert_eq!(Correction::new(0.0, vec![(0, 100)]), None);
        assert_eq!(Correction::new(f64::NAN, vec![(0, 100)]), None);
    }

    #[test]
    fn srt_timings_move_and_text_stays() {
        let srt = "1\r\n00:00:01,000 --> 00:00:03,500\r\nHello --> there\r\n\r\n2\r\n00:01:05,250 --> 00:01:07,000\r\nLater\r\n";
        let (out, f) = two_pieces().apply(srt.as_bytes());
        assert_eq!(f, Some(Format::Srt));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1\r\n00:00:03,000 --> 00:00:05,500\r\nHello --> there\r\n\r\n2\r\n00:02:37,650 --> 00:02:39,400\r\nLater\r\n"
        );
    }

    #[test]
    fn vtt_timings_move_and_cue_settings_stay() {
        let vtt = "\u{feff}WEBVTT\n\n00:01.000 --> 00:03.000 line:90% align:start\n<i>Hi</i>\n\nNOTE x\n\n01:05.000 --> 01:06.000\nLater\n";
        let (out, f) = two_pieces().apply(vtt.as_bytes());
        assert_eq!(f, Some(Format::Vtt));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\u{feff}WEBVTT\n\n00:00:03.000 --> 00:00:05.000 line:90% align:start\n<i>Hi</i>\n\nNOTE x\n\n00:02:37.400 --> 00:02:38.400\nLater\n"
        );
    }

    #[test]
    fn ass_dialogue_moves_by_its_format_line_and_keeps_commas_in_text() {
        let ass = "[Script Info]\nTitle: x\n\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\\pos(5,5)}Hi, you, 0:00:09.00\nComment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,note\nDialogue: 0,0:01:05.00,0:01:06.00,Default,,0,0,0,,Later\n";
        let (out, f) = two_pieces().apply(ass.as_bytes());
        assert_eq!(f, Some(Format::Ass));
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,{\\pos(5,5)}Hi, you, 0:00:09.00\n"), "{out}");
        assert!(out.contains("Comment: 0,0:00:01.00,0:00:02.00,"), "{out}");
        assert!(
            out.contains("Dialogue: 0,0:02:37.40,0:02:38.40,Default,"),
            "{out}"
        );
        assert!(
            out.starts_with("[Script Info]\nTitle: x\n\n[V4+ Styles]\nFormat: Name, Fontname\n")
        );
    }

    #[test]
    fn ass_with_its_own_field_order_is_read_by_name() {
        let ass = "[Events]\nFormat: Start, End, Text\nDialogue: 0:00:01.00,0:00:02.00,Hi\n";
        let (out, _) = two_pieces().apply(ass.as_bytes());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[Events]\nFormat: Start, End, Text\nDialogue: 0:00:03.00,0:00:04.00,Hi\n"
        );
    }

    #[test]
    fn only_a_blocks_timing_line_moves_and_ass_is_known_by_its_shape() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nShe said 00:00:01,000 --> 00:00:02,000\n00:00:10,000 --> 00:00:11,000\n[Events] was the title\n";
        let (out, f) = two_pieces().apply(srt.as_bytes());
        assert_eq!(f, Some(Format::Srt), "a mention of [Events] in a cue");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "1\n00:00:03,000 --> 00:00:04,000\nShe said 00:00:01,000 --> 00:00:02,000\n00:00:10,000 --> 00:00:11,000\n[Events] was the title\n"
        );
    }

    #[test]
    fn clocks_too_large_to_hold_are_left_alone() {
        assert_eq!(parse_clock("99999999999999999:00:00.000"), None);
        assert_eq!(parse_clock("9223372036854775:00.000"), None);
        let far = Correction::new(1.0, vec![(0, i64::MAX)]).unwrap();
        assert_eq!(far.cue(1_000, 2_000), (i64::MAX, i64::MAX));
    }

    #[test]
    fn a_body_that_is_not_utf8_passes_through() {
        let body = b"1\n00:00:01,000 --> 00:00:02,000\n\xff\xfe\n";
        assert_eq!(two_pieces().apply(body), (body.to_vec(), None));
    }

    #[test]
    fn clocks_read_every_written_form() {
        assert_eq!(parse_clock("01:02:03,456"), Some(3_723_456));
        assert_eq!(parse_clock("02:03.456"), Some(123_456));
        assert_eq!(parse_clock("1:02:03.45"), Some(3_723_450));
        assert_eq!(parse_clock("1:02:03.4"), Some(3_723_400));
        assert_eq!(parse_clock("12"), None);
        assert_eq!(parse_clock("a:00.000"), None);
        assert_eq!(ass_clock(3_723_456), "1:02:03.46");
        assert_eq!(clock(3_723_456, ','), "01:02:03,456");
    }
}
