//! A theme as CSS custom properties (contracts/css-tokens.md).

use super::resolve::{Kind, PaletteRole, Theme};
use super::value::Density;

const REM_PX: f64 = 16.0;
const TYPE_STEPS: [i32; 6] = [-1, 0, 1, 2, 3, 4];

/// `v` to four decimals with trailing zeros dropped, so `1.2000000000000002`
/// prints as `1.2`.
fn num(v: f64) -> String {
    let fixed = format!("{v:.4}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    match trimmed {
        "-0" | "" => "0".to_owned(),
        other => other.to_owned(),
    }
}

/// Every declaration of the `:root` block as name and value, in emission order.
pub fn declarations(theme: &Theme) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |name: String, value: String| out.push((name, value));

    push("color-scheme".to_owned(), theme.scheme.label().to_owned());
    for role in PaletteRole::ALL {
        push(
            format!("--px-color-{}", role.label()),
            theme.palette.get(*role).to_css(),
        );
    }
    for kind in Kind::ALL {
        push(
            format!("--px-color-kind-{}", kind.label()),
            theme.kind.get(*kind).to_css(),
        );
    }
    push("--px-font-ui".to_owned(), theme.ui.css().to_owned());
    push(
        "--px-font-display".to_owned(),
        theme.display.css().to_owned(),
    );
    push("--px-type-base".to_owned(), format!("{}px", theme.base_px));
    push("--px-type-scale".to_owned(), num(theme.scale));
    for step in TYPE_STEPS {
        let px = f64::from(theme.base_px) * theme.scale.powi(step);
        push(
            format!("--px-type-step-{step}"),
            format!("{}rem", num(px / REM_PX)),
        );
    }
    let space_unit = match theme.density {
        Density::Comfortable => 8,
        Density::Compact => 6,
    };
    push("--px-space-unit".to_owned(), format!("{space_unit}px"));
    push("--px-radius".to_owned(), format!("{}px", theme.radius_px));
    push("--px-border".to_owned(), format!("{}px", theme.border_px));
    push(
        "--px-motion-duration".to_owned(),
        format!("{}ms", theme.duration_ms),
    );
    push(
        "--px-motion-easing".to_owned(),
        theme.easing.css().to_owned(),
    );
    push("--px-motion-focus-scale".to_owned(), num(theme.focus_scale));
    push(
        "--px-effect-blur".to_owned(),
        format!("{}px", theme.effects.blur_px),
    );
    push(
        "--px-effect-vignette".to_owned(),
        num(theme.effects.vignette),
    );
    push("--px-effect-glow".to_owned(), num(theme.effects.glow));
    out
}

/// The theme as one `:root { … }` block.
pub fn emit(theme: &Theme) -> String {
    let mut css = String::from(":root {\n");
    for (name, value) in declarations(theme) {
        css.push_str(&format!("  {name}: {value};\n"));
    }
    css.push_str("}\n");
    css
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::theme::{shipped, DEFAULT};

    const SHEET: &str = include_str!("../../assets/pharos.css");
    /// Marks a declaration that is deliberately the same in every theme.
    const NOT_THEMED: &str = "/* not themed: ";

    const TOKEN_NAMES: &[&str] = &[
        "--px-color-bg",
        "--px-color-surface",
        "--px-color-surface-raised",
        "--px-color-overlay",
        "--px-color-border",
        "--px-color-fg",
        "--px-color-fg-muted",
        "--px-color-accent",
        "--px-color-accent-fg",
        "--px-color-focus",
        "--px-color-success",
        "--px-color-warning",
        "--px-color-danger",
        "--px-color-progress",
        "--px-color-badge",
        "--px-color-kind-movie",
        "--px-color-kind-show",
        "--px-color-kind-music",
        "--px-color-kind-book",
        "--px-color-kind-live",
        "--px-font-ui",
        "--px-font-display",
        "--px-type-base",
        "--px-type-scale",
        "--px-type-step--1",
        "--px-type-step-0",
        "--px-type-step-1",
        "--px-type-step-2",
        "--px-type-step-3",
        "--px-type-step-4",
        "--px-space-unit",
        "--px-radius",
        "--px-border",
        "--px-motion-duration",
        "--px-motion-easing",
        "--px-motion-focus-scale",
        "--px-effect-blur",
        "--px-effect-vignette",
        "--px-effect-glow",
    ];

    fn night() -> Theme {
        shipped().resolve(DEFAULT).unwrap().theme
    }

    fn value_of(css: &str, name: &str) -> String {
        let prefix = format!("  {name}: ");
        css.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .and_then(|v| v.strip_suffix(';'))
            .unwrap()
            .to_owned()
    }

    #[test]
    fn the_block_opens_with_the_colour_scheme_and_first_colour() {
        let css = emit(&night());
        assert!(
            css.starts_with(":root {\n  color-scheme: dark;\n  --px-color-bg: #0e1116;\n"),
            "{css}"
        );
        assert!(css.ends_with("}\n"));
        assert_eq!(css.matches(":root").count(), 1);
    }

    #[test]
    fn every_contract_token_is_emitted_exactly_once() {
        let css = emit(&night());
        for name in TOKEN_NAMES {
            assert_eq!(css.matches(&format!("  {name}: ")).count(), 1, "{name}");
        }
        assert_eq!(declarations(&night()).len(), TOKEN_NAMES.len() + 1);
    }

    #[test]
    fn no_value_carries_float_noise() {
        for theme in shipped()
            .names()
            .map(|n| shipped().resolve(n).unwrap().theme)
        {
            let css = emit(&theme);
            assert!(!css.contains("000000000"), "{}: {css}", theme.name);
        }
    }

    #[test]
    fn type_steps_follow_base_times_scale_to_the_n_in_rem() {
        let css = emit(&night());
        assert_eq!(value_of(&css, "--px-type-base"), "16px");
        assert_eq!(value_of(&css, "--px-type-scale"), "1.2");
        assert_eq!(value_of(&css, "--px-type-step--1"), "0.8333rem");
        assert_eq!(value_of(&css, "--px-type-step-0"), "1rem");
        assert_eq!(value_of(&css, "--px-type-step-1"), "1.2rem");
        assert_eq!(value_of(&css, "--px-type-step-4"), "2.0736rem");
    }

    #[test]
    fn units_and_lists_follow_the_contract() {
        let css = emit(&night());
        assert_eq!(value_of(&css, "--px-space-unit"), "8px");
        assert_eq!(value_of(&css, "--px-radius"), "8px");
        assert_eq!(value_of(&css, "--px-border"), "1px");
        assert_eq!(value_of(&css, "--px-motion-duration"), "180ms");
        assert_eq!(
            value_of(&css, "--px-motion-easing"),
            "cubic-bezier(0.2, 0, 0, 1)"
        );
        assert_eq!(value_of(&css, "--px-motion-focus-scale"), "1.05");
        assert_eq!(value_of(&css, "--px-effect-blur"), "24px");
        assert_eq!(
            value_of(&css, "--px-font-ui"),
            "system-ui, -apple-system, \"Segoe UI\", sans-serif"
        );
    }

    #[test]
    fn compact_density_and_light_scheme_show_in_the_block() {
        let mut theme = night();
        theme.density = Density::Compact;
        theme.scheme = crate::theme::value::Scheme::Light;
        let css = emit(&theme);
        assert_eq!(value_of(&css, "--px-space-unit"), "6px");
        assert!(css.starts_with(":root {\n  color-scheme: light;\n"));
    }

    #[test]
    fn emit_is_built_from_declarations() {
        let theme = night();
        let rebuilt: String = declarations(&theme)
            .iter()
            .map(|(n, v)| format!("  {n}: {v};\n"))
            .collect();
        assert_eq!(emit(&theme), format!(":root {{\n{rebuilt}}}\n"));
    }

    #[test]
    fn numbers_round_to_four_decimals_and_trim() {
        assert_eq!(num(1.2000000000000002), "1.2");
        assert_eq!(num(1.0), "1");
        assert_eq!(num(0.0), "0");
        assert_eq!(num(0.83333333), "0.8333");
        assert_eq!(num(-0.00001), "0");
    }

    fn extract_root_block(sheet: &str) -> (&str, usize, usize) {
        let start = sheet.find(":root {").expect("missing :root {");
        let rest = sheet.get(start..).expect("valid start slice");
        let mut offset = 0;
        let mut end_rel = None;
        for line in rest.split_inclusive('\n') {
            offset += line.len();
            if line == "}\n" {
                end_rel = Some(offset);
                break;
            }
        }
        let end = start + end_rel.expect("missing closing }\\n for :root");
        (
            sheet.get(start..end).expect("valid root block slice"),
            start,
            end,
        )
    }

    #[test]
    fn the_sheet_root_is_the_default_theme() {
        let (root_block, _, _) = extract_root_block(SHEET);
        assert_eq!(root_block, emit(&shipped().resolve(DEFAULT).unwrap().theme));
    }

    #[test]
    fn the_sheet_has_no_colour_literal_outside_root() {
        let (_, root_start, root_end) = extract_root_block(SHEET);
        let mut rest_without_root = String::with_capacity(SHEET.len());
        rest_without_root.push_str(SHEET.get(..root_start).expect("valid prefix slice"));
        rest_without_root.push_str(SHEET.get(root_end..).expect("valid suffix slice"));

        let rest_without_root: String = rest_without_root
            .lines()
            .filter(|line| !line.contains(NOT_THEMED))
            .map(|line| format!("{line}\n"))
            .collect();
        let mut text = String::with_capacity(rest_without_root.len());
        let mut chars = rest_without_root.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '/' && chars.peek() == Some(&'*') {
                chars.next();
                while let Some(inner) = chars.next() {
                    if inner == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            } else {
                text.push(c);
            }
        }

        const BANNED_WORDS: &[&str] = &[
            "white", "black", "red", "green", "blue", "gray", "grey", "yellow", "orange", "purple",
            "pink",
        ];

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            if line.contains("rgb(")
                || line.contains("rgba(")
                || line.contains("hsl(")
                || line.contains("hsla(")
            {
                panic!("offending line containing colour function: {line}");
            }

            if let Some((_prop, val)) = line.split_once(':') {
                let mut search_from = val;
                while let Some(hash_pos) = search_from.find('#') {
                    let after_hash = search_from
                        .get(hash_pos + 1..)
                        .expect("valid after_hash slice");
                    let hex_count = after_hash
                        .chars()
                        .take_while(|c| c.is_ascii_hexdigit())
                        .count();
                    let next_char = after_hash.chars().nth(hex_count);
                    let is_boundary = next_char.is_none_or(|c| !c.is_ascii_alphanumeric());
                    if (3..=8).contains(&hex_count) && is_boundary {
                        panic!("offending line containing hex colour: {line}");
                    }
                    search_from = after_hash;
                }

                for token in val.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                {
                    if !token.is_empty() {
                        for banned in BANNED_WORDS {
                            if token.eq_ignore_ascii_case(banned) {
                                panic!("offending line containing colour word '{banned}': {line}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// The bodies of every `@media (prefers-reduced-motion: reduce)` block.
    fn reduced_motion_blocks(sheet: &str) -> String {
        const OPEN: &str = "@media (prefers-reduced-motion: reduce) {";
        let mut out = String::new();
        let mut rest = sheet;
        while let Some(at) = rest.find(OPEN) {
            let body = rest.get(at + OPEN.len()..).expect("valid slice");
            let mut depth = 1;
            let end = body
                .char_indices()
                .find(|&(_, c)| {
                    match c {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .map_or(body.len(), |(i, _)| i);
            out.push_str(body.get(..end).expect("valid slice"));
            rest = body.get(end..).expect("valid slice");
        }
        out
    }

    /// The declarations of the first rule whose selector list ends with
    /// `selector`, in `css`.
    fn rule<'a>(css: &'a str, selector: &str) -> &'a str {
        let open = format!("{selector} {{");
        let at = css
            .find(&open)
            .unwrap_or_else(|| panic!("no rule for {selector}"));
        let body = css.get(at + open.len()..).expect("valid slice");
        body.get(..body.find('}').expect("closed rule"))
            .expect("valid slice")
    }

    /// V482: the seek bar's sheen never runs under reduced motion or while
    /// the chrome is hidden, and its knob and ticks do not animate under
    /// reduced motion.
    #[test]
    fn the_seek_bar_holds_still_for_reduced_motion_and_while_idle() {
        let reduced = reduced_motion_blocks(SHEET);
        assert!(
            rule(&reduced, ".pharos-seek:hover .pharos-seek-played::after")
                .contains("animation: none"),
            "{reduced}"
        );
        let still = rule(&reduced, ".pharos-seek-knob");
        assert!(still.contains("transition: none"), "{still}");
        assert!(
            reduced.contains(".pharos-seek-track > .pharos-seek-chapter,"),
            "{reduced}"
        );
        assert!(
            rule(SHEET, ".pharos-player.is-idle .pharos-seek-played::after")
                .contains("animation: none")
        );
        // Only the pointer starts the sheen: no bare rule animates the fill.
        assert!(!rule(SHEET, ".pharos-seek-played::after").contains("animation"));
    }

    /// V491: every controls effect but Fade (the plain idle rule) has rules
    /// of its own, and reduced motion strips their motion back to a fade.
    #[test]
    fn every_controls_effect_has_rules_and_reduced_motion_flattens_them() {
        use crate::native::playback::OverlayEffect;
        for fx in OverlayEffect::ALL {
            if fx == OverlayEffect::Fade {
                continue;
            }
            let sel = format!(":root[data-overlay-fx=\"{}\"]", fx.as_str());
            assert!(SHEET.contains(&sel), "no rule for {sel}");
        }
        let reduced = reduced_motion_blocks(SHEET);
        for stop in [
            "transform: none !important",
            "animation: none !important",
            "mask: none !important",
        ] {
            assert!(reduced.contains(stop), "{stop} missing: {reduced}");
        }
    }

    /// B581: every block the sheet opens it closes, so no rule after an
    /// unclosed `@media` lands inside it (the admin Duplicates rules did,
    /// and only applied in a narrow window).
    #[test]
    fn the_sheet_closes_every_block() {
        let mut depth = 0_i32;
        let mut rest = SHEET;
        while let Some(c) = rest.chars().next() {
            if let Some(after) = rest.strip_prefix("/*") {
                rest = after
                    .find("*/")
                    .map_or("", |e| after.get(e + 2..).expect("valid slice"));
                continue;
            }
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            assert!(
                depth >= 0,
                "a block closed twice before: {}",
                &rest[..rest.len().min(80)]
            );
            rest = rest.get(c.len_utf8()..).expect("valid slice");
        }
        assert_eq!(depth, 0, "blocks left open at the end of the sheet");
    }

    /// V496: the what's-new demo plays every library transition from its own
    /// `data-library-transition`, not the page's, and holds still under
    /// reduced motion like a library's cards.
    #[test]
    fn the_whats_new_demo_plays_each_transition_from_its_own_attribute() {
        use crate::native::playback::LibraryTransition;
        for fx in LibraryTransition::ALL {
            if fx == LibraryTransition::Fade {
                continue;
            }
            let own = format!(
                ".pharos-whats-new-demo[data-library-transition=\"{}\"] .pharos-arrive {{",
                fx.as_str()
            );
            assert!(SHEET.contains(&own), "no demo rule for {}", fx.as_str());
        }
        assert!(SHEET.contains(
            ":is(.pharos-browse, .pharos-artist, .pharos-whats-new-demo) .pharos-arrive {"
        ));
        let reduced = reduced_motion_blocks(SHEET);
        assert!(
            rule(
                &reduced,
                ":is(.pharos-browse, .pharos-artist, .pharos-whats-new-demo) .pharos-arrive::after"
            )
            .contains("animation: none !important"),
            "{reduced}"
        );
    }

    /// V550: a grid that has just arrived holds the hover lift, art and
    /// glow both, until the pointer moves, and never holds the focus lift.
    #[test]
    fn an_arrived_grid_holds_the_hover_lift_but_not_focus() {
        let held = ".pharos-grid[data-lift-held] .pharos-poster:hover:not(:focus-visible) .pharos-poster-art";
        assert!(rule(SHEET, held).contains("transform: translateZ(0)"));
        assert!(SHEET.contains(&format!("{held}::before,\n{held}::after {{")));
        assert!(rule(SHEET, &format!("{held}::after")).contains("opacity: 0"));
    }

    /// 051 FR-301: every colour and background but the default has its
    /// rule, and the cue draws from the variables those rules set.
    #[test]
    fn each_subtitle_look_choice_has_its_rule() {
        use crate::native::subtitle_look::{Background, Colour};
        for colour in Colour::ALL.into_iter().filter(|c| *c != Colour::default()) {
            let attr = format!(":root[data-subtitle-colour=\"{}\"]", colour.attr());
            assert!(
                rule(SHEET, &attr).contains("--pharos-subtitle-colour"),
                "{attr}"
            );
        }
        for bg in Background::ALL
            .into_iter()
            .filter(|b| *b != Background::default())
        {
            let attr = format!(":root[data-subtitle-background=\"{}\"]", bg.as_str());
            assert!(
                rule(SHEET, &attr).contains("--pharos-subtitle-box"),
                "{attr}"
            );
        }
        assert!(SHEET.contains("color: var(--pharos-subtitle-colour)"));
        assert!(SHEET.contains("background: var(--pharos-subtitle-box)"));
    }

    #[test]
    fn the_subtitle_demo_scales_like_the_player() {
        use crate::native::playback::SubtitleSize;
        for size in SubtitleSize::ALL {
            if size == SubtitleSize::Medium {
                continue;
            }
            let attr = format!("[data-subtitle-size=\"{}\"]", size.as_str());
            let player = rule(SHEET, &format!(":root{attr}"));
            let demo = rule(SHEET, &format!(".pharos-whats-new-subs{attr}"));
            assert_eq!(player.trim(), demo.trim(), "{}", size.as_str());
        }
        assert!(rule(SHEET, ".pharos-whats-new-cue").contains("var(--pharos-subtitle-scale)"));
    }

    #[test]
    fn the_sheet_uses_no_pre_010_variable() {
        const OLD_VARS: &[&str] = &[
            "--bg)",
            "--fg)",
            "--muted)",
            "--accent)",
            "--tile-bg)",
            "--error)",
        ];
        for var in OLD_VARS {
            assert!(
                !SHEET.contains(var),
                "found pre-010 variable {var} in sheet"
            );
        }
    }
}
