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

/// The attribute names of the rsx element whose `{` opens at `open`:
/// `name: value,` pairs up to its first child.
fn attributes(body: &str, open: usize) -> Vec<String> {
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
        names.push(rest[..name_len].trim_matches('"').to_owned());
        i += skipped + name_len + (rest[name_len..].len() - after.len()) + 1;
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
                i += 1;
                break;
            }
            i += 1;
        }
    }
    names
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
            if !attributes(&body, open).iter().any(|a| a == "role") {
                let line = body[..start].matches('\n').count() + 1;
                missing.push(format!("{file}:{line} {token} ({kind} line)"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{} lines have no role (error lines need role=\"alert\", status lines role=\"status\"):\n{}",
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
}
