//! Source-wide checks on what the UI says and how it says it (spec 051 G7).
//! They read this crate's `src/` as text, so a line added anywhere in the
//! UI is counted without a render harness for it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

/// Every `.rs` file under `src/`, as (path relative to `src/`, text with
/// its unit-test module cut off: tests quote retired words and bare markup
/// on purpose).
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    files
        .into_iter()
        .filter(|p| !p.ends_with("ui_text_tests.rs"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            let body = match text.find("\n#[cfg(test)]\nmod tests") {
                Some(at) => text[..at].to_owned(),
                None => text,
            };
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, body)
        })
        .collect()
}

/// The Kobo app's sources, read the same way: its words are the fourth
/// app's (FR-701).
fn kobo_sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../kobo/app/src");
    let Ok(dir) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut files: Vec<_> = dir
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            let body = match text.find("\n#[cfg(test)]\nmod tests") {
                Some(at) => text[..at].to_owned(),
                None => text,
            };
            (
                format!("kobo/{}", p.file_name().unwrap().to_string_lossy()),
                body,
            )
        })
        .collect()
}

/// The string literals in `body` outside line comments, with their line.
fn literals(body: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in body.lines().enumerate() {
        let code = line.trim_start();
        if code.starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find('"') {
            let after = &rest[at + 1..];
            let mut end = None;
            let mut escaped = false;
            for (i, c) in after.char_indices() {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    end = Some(i);
                    break;
                }
            }
            let Some(end) = end else { break };
            out.push((n + 1, after[..end].to_owned()));
            rest = &after[end + 1..];
        }
    }
    out
}

/// Words FR-701 retired for copies on the device: the apps say Download,
/// Downloads, "Remove download" and "On this device" (FR-904).
const RETIRED: &[&str] = &[
    "keep offline",
    "keep for offline",
    "kept for offline",
    "keeping books",
    "kept by hand",
    "kept on this",
    "books kept",
    "offline music",
    "remove from device",
    "download and read",
    "on this reader",
    "couldn't keep it",
];

/// V1595 (FR-701): no string in the web, phone, TV or Kobo UI uses a
/// retired word for a download.
#[test]
fn no_ui_string_uses_a_retired_download_word() {
    let mut found = Vec::new();
    let mut strings = 0;
    for (file, body) in sources().into_iter().chain(kobo_sources()) {
        for (line, text) in literals(&body) {
            strings += 1;
            // Log lines are not the UI's words.
            if text.starts_with("pharos:") || text.starts_with("palette:") {
                continue;
            }
            let lower = text.to_lowercase();
            if let Some(word) = RETIRED.iter().find(|w| lower.contains(*w)) {
                found.push(format!("{file}:{line} \"{text}\" ({word})"));
            } else if text == "Kept" || text == "Not kept" {
                found.push(format!("{file}:{line} \"{text}\""));
            }
        }
    }
    assert!(found.is_empty(), "retired words:\n{}", found.join("\n"));
    assert!(strings > 5_000, "read {strings} strings");
    assert!(
        kobo_sources().len() > 3,
        "the Kobo app's sources are read too"
    );
}

#[test]
fn literals_are_read_outside_comments() {
    let body = "// \"Keep offline\"\nlet a = \"one\"; f(\"t\\\"wo\");";
    assert_eq!(
        literals(body),
        [(2, "one".to_owned()), (2, "t\\\"wo".to_owned())]
    );
}

/// The attribute names of the rsx element whose `{` opens at `open`.
fn attributes(body: &str, open: usize) -> Vec<String> {
    attribute_list(body, open)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// The `name: value,` pairs of the rsx element whose `{` opens at `open`,
/// up to its first child, each value as its source text.
fn attribute_list(body: &str, open: usize) -> Vec<(String, String)> {
    let bytes = body.as_bytes();
    let mut i = open + 1;
    let mut names = Vec::new();
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let rest = &body[i..];
        let rest = rest.strip_prefix("r#").unwrap_or(rest);
        let skipped = body.len() - i - rest.len();
        let name_len = if let Some(quoted) = rest.strip_prefix('"') {
            match quoted.find('"') {
                Some(end)
                    if quoted[..end]
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '-') =>
                {
                    end + 2
                }
                _ => break,
            }
        } else {
            rest.find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(0)
        };
        if name_len == 0 {
            break;
        }
        let after = rest[name_len..].trim_start();
        if !after.starts_with(':') || after.starts_with("::") {
            break;
        }
        let name = rest[..name_len].trim_matches('"').to_owned();
        i += skipped + name_len + (rest[name_len..].len() - after.len()) + 1;
        let value_from = i;
        // Skip the value to the comma that ends it.
        let (mut depth, mut in_str) = (0i32, false);
        while i < bytes.len() {
            let c = bytes[i];
            if in_str {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == b'"' {
                    in_str = false;
                }
            } else if c == b'"' {
                in_str = true;
            } else if matches!(c, b'(' | b'[' | b'{') {
                depth += 1;
            } else if matches!(c, b')' | b']' | b'}') {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            } else if c == b',' && depth == 0 {
                break;
            }
            i += 1;
        }
        names.push((name, body[value_from..i.min(body.len())].trim().to_owned()));
        if bytes.get(i) == Some(&b',') {
            i += 1;
        }
    }
    names
}

/// Why `role`'s value (its source text) is wrong for a line of `kind`, or
/// `None`: an error line says `alert`, a status line `status`, `alert` or,
/// for a countdown, `timer` (the live role for one). The value must be a
/// string literal, or an `if … { … } else { … }` whose every branch is one
/// in turn; any other value (a call, a variable, a `match`) cannot be
/// checked here and is refused.
fn role_problem(kind: &str, value: &str) -> Option<String> {
    let allowed: &[&str] = if kind == "error" {
        &["alert"]
    } else {
        &["status", "alert", "timer"]
    };
    let said = match role_literals(value) {
        Ok(said) => said,
        Err(part) => return Some(format!("role part {part} is not a literal")),
    };
    said.iter()
        .find(|r| !allowed.contains(r))
        .map(|r| format!("role \"{r}\" (wants {})", allowed.join(" or ")))
}

/// Every role `value` can give: a string literal, or an if/else chain of
/// them. `Err` names the first part that is neither.
fn role_literals(value: &str) -> Result<Vec<&str>, String> {
    let v = value.trim();
    if let Some(inner) = v.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        if !inner.contains('"') {
            return Ok(vec![inner]);
        }
    }
    let Some(rest) = v.strip_prefix("if ") else {
        return Err(v.to_owned());
    };
    // The condition runs to the first `{`; the branch to its match.
    let open = rest.find('{').ok_or_else(|| v.to_owned())?;
    let (branch, after) = braced(&rest[open..]).ok_or_else(|| v.to_owned())?;
    let mut out = role_literals(branch)?;
    let after = after.trim_start();
    let Some(other) = after.strip_prefix("else") else {
        return Err(format!("{v} (no else)"));
    };
    let other = other.trim();
    if other.starts_with("if ") {
        out.extend(role_literals(other)?);
    } else {
        let (branch, tail) = braced(other).ok_or_else(|| other.to_owned())?;
        if !tail.trim().is_empty() {
            return Err(tail.trim().to_owned());
        }
        out.extend(role_literals(branch)?);
    }
    Ok(out)
}

/// `{ inner } rest` → (inner, rest), braces in string literals aside.
fn braced(text: &str) -> Option<(&str, &str)> {
    let body = text.strip_prefix('{')?;
    let (mut depth, mut in_str, mut escaped) = (0usize, false, false);
    for (i, c) in body.char_indices() {
        if in_str {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' if depth == 0 => return Some((&body[..i], &body[i + 1..])),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// What a class token marks: an error line or a status line.
fn line_kind(token: &str) -> Option<&'static str> {
    if token == "pharos-error"
        || token.ends_with("-error")
        || token.ends_with("-problem")
        || token.ends_with("-failed")
    {
        Some("error")
    } else if token == "pharos-notice" || token.ends_with("-status") || token.ends_with("-notice") {
        Some("status")
    } else {
        None
    }
}

/// Lines that carry a status class but are not lines a screen reader
/// should be told about on their own, with why. Each must still match.
const NOT_LIVE: &[(&str, &str, &str)] = &[
    (
        "views/scan_progress.rs",
        "pharos-scan-status",
        "a progress bar exposes its own value; a live line would be read at every percent",
    ),
    (
        "native/mixes.rs",
        "pharos-mix-status",
        "sits inside the mix line, which is the status region",
    ),
    (
        "views/admin.rs",
        "pharos-admin-plugin-status",
        "a badge on each row of a list, not a line that changes",
    ),
];

/// V1594 (FR-703): every error line has a `role` (`alert`), and every
/// status line a `role` (`status`, or `alert` when it can be an error), so
/// a screen reader hears it when it appears. Counted over every element
/// whose class marks it as one.
#[test]
fn every_error_and_status_line_has_a_role() {
    let mut missing = Vec::new();
    let mut counted = (0, 0);
    let mut exempt_seen = vec![false; NOT_LIVE.len()];
    for (file, body) in sources() {
        let mut from = 0;
        while let Some(at) = body[from..].find("class: \"") {
            let start = from + at + "class: \"".len();
            let end = start + body[start..].find('"').unwrap();
            from = end;
            let Some((token, kind)) = body[start..end]
                .split_whitespace()
                .find_map(|t| line_kind(t).map(|k| (t, k)))
            else {
                continue;
            };
            if let Some(n) = NOT_LIVE
                .iter()
                .position(|(f, t, _)| *f == file && *t == token)
            {
                exempt_seen[n] = true;
                continue;
            }
            match kind {
                "error" => counted.0 += 1,
                _ => counted.1 += 1,
            }
            let open = body[..start].rfind('{').unwrap();
            let line = body[..start].matches('\n').count() + 1;
            match attribute_list(&body, open)
                .iter()
                .find(|(name, _)| name == "role")
            {
                None => missing.push(format!("{file}:{line} {token} ({kind} line)")),
                Some((_, value)) => {
                    if let Some(why) = role_problem(kind, value) {
                        missing.push(format!("{file}:{line} {token} ({kind} line): {why}"));
                    }
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{} lines have no role or the wrong one (error lines need role=\"alert\", status lines role=\"status\"):\n{}",
        missing.len(),
        missing.join("\n")
    );
    // The count is how the test shows it saw them: a parse that found none
    // would pass vacuously.
    assert!(counted.0 >= 40 && counted.1 >= 20, "counted {counted:?}");
    for (n, seen) in exempt_seen.iter().enumerate() {
        assert!(*seen, "stale exemption {:?}", NOT_LIVE[n]);
    }
}

#[test]
fn the_attribute_reader_stops_at_the_first_child() {
    let src = r#"p { class: "pharos-error", role: if e { "alert" } else { "status" }, "{text}" }"#;
    assert_eq!(attributes(src, 2), ["class", "role"]);
    let src = "div {\n    class: \"x\",\n    \"data-end\": match y { _ => \"a\" },\n    p { \"role: no\" }\n}";
    assert_eq!(attributes(src, 4), ["class", "data-end"]);
    let src = r#"button { r#type: "button", onclick: move |_| f(a, b), "Go" }"#;
    assert_eq!(attributes(src, 7), ["type", "onclick"]);
    let src = r#"p { class: "x", role: "alert", "{t}" }"#;
    assert_eq!(
        attribute_list(src, 2)[1],
        ("role".to_owned(), "\"alert\"".to_owned())
    );
}

#[test]
fn a_role_must_be_the_one_its_line_needs() {
    assert_eq!(role_problem("error", "\"alert\""), None);
    assert_eq!(role_problem("status", "\"status\""), None);
    assert_eq!(
        role_problem("status", r#"if e { "alert" } else { "status" }"#),
        None
    );
    assert!(role_problem("error", "\"presentation\"").is_some());
    assert!(role_problem("error", "\"status\"").is_some());
    assert!(role_problem("error", r#"if e { "alert" } else { "status" }"#).is_some());
    assert!(role_problem("status", "\"none\"").is_some());
    assert!(role_problem("status", "role_of(x)").is_some());
    // A branch it cannot read is refused, however the others read.
    assert!(role_problem("status", r#"if e { "alert" } else { role_of(x) }"#).is_some());
    assert!(role_problem("error", r#"if e { "alert" } else { r }"#).is_some());
    assert!(role_problem("status", r#"match e { _ => "status" }"#).is_some());
    assert!(role_problem("status", r#"if e { "alert" }"#).is_some());
    assert_eq!(
        role_problem(
            "status",
            r#"if a { "alert" } else if b { "timer" } else { "status" }"#
        ),
        None
    );
}
