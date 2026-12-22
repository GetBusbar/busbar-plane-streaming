// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Verifies plugin source files do not reference internal `busbar_plugin_sdk` wire paths directly.

use std::collections::BTreeMap;

/// The SDK's crate name: every banned path starts here.
const ROOT: &str = "busbar_plugin_sdk";

/// First segments under the root a plugin may not name: the wire modules.
const MODULES: &[&str] = &[
    "__wire", "records", "ffi", "types", "call", "wire", "bridge", "kinds",
];

/// Two-segment paths a plugin may not name: a kind's tags, the host table, the raw NEED surface.
const PAIRS: &[(&str, &str)] = &[
    ("need", "need"),
    ("need", "ChainBytes"),
    ("host", "Host"),
    ("host", "HostFns"),
    ("secret", "tag"),
    ("auth", "tag"),
    ("hook", "tag"),
    ("export", "tag"),
    ("store", "tag"),
    ("plane", "tag"),
    ("transport", "tag"),
];

/// Items a plugin may not name directly under the root: the call and out shapes, the status, the host table.
const ITEMS: &[&str] = &["Call", "RawOut", "Status", "HostFns"];

#[derive(PartialEq)]
enum Tok {
    Word(String),
    Path,
    Open,
    Close,
    Comma,
}

/// Each banned SDK path in `src`, with its 1-based line (`busbar_plugin_sdk::records`, `..::secret::tag`),
/// named from the crate root or from a name an import binds.
fn scan(src: &str) -> Vec<(usize, String)> {
    let toks = tokens(src);
    let names = bound_names(&toks);
    let mut found = Vec::new();
    for (i, (_, tok)) in toks.iter().enumerate() {
        let Tok::Word(word) = tok else {
            continue;
        };
        if !is_path(&toks, i + 1) {
            continue;
        }
        if word == ROOT {
            walk_tree(&toks, i + 2, &mut vec![ROOT.to_owned()], &mut found);
        } else if i == 0 || !is_path(&toks, i - 1) {
            if let Some(path) = names.get(word) {
                walk_tree(&toks, i + 2, &mut path.clone(), &mut found);
            }
        }
    }
    found
}

fn is_path(toks: &[(usize, Tok)], at: usize) -> bool {
    toks.get(at).is_some_and(|t| t.1 == Tok::Path)
}

/// The local names `toks` imports from the SDK, each with the path it stands for. An import may go
/// through a name bound further down, so the imports are read until they bind nothing new.
fn bound_names(toks: &[(usize, Tok)]) -> BTreeMap<String, Vec<String>> {
    let mut names = BTreeMap::new();
    loop {
        let known = names.len();
        for (i, (_, tok)) in toks.iter().enumerate() {
            let imports = match tok {
                Tok::Word(word) if word == "crate" => {
                    i > 0 && matches!(&toks[i - 1].1, Tok::Word(word) if word == "extern")
                }
                Tok::Word(word) => word == "use",
                _ => false,
            };
            if imports {
                bind_tree(toks, i + 1, &mut Vec::new(), &mut names);
            }
        }
        if names.len() == known {
            return names;
        }
    }
}

/// Binds the names of the use-tree at `toks[at..]` under `prefix`; returns the index past it.
fn bind_tree(
    toks: &[(usize, Tok)],
    at: usize,
    prefix: &mut Vec<String>,
    names: &mut BTreeMap<String, Vec<String>>,
) -> usize {
    match toks.get(at) {
        Some((_, Tok::Path)) if prefix.is_empty() => bind_tree(toks, at + 1, prefix, names),
        Some((_, Tok::Word(seg))) => {
            let depth = prefix.len();
            match names.get(seg) {
                Some(path) if depth == 0 => prefix.extend(path.iter().cloned()),
                // `self` in a group is the path before the group.
                _ if depth > 0 && seg == "self" => {}
                _ => prefix.push(seg.clone()),
            }
            let end = if is_path(toks, at + 1) {
                bind_tree(toks, at + 2, prefix, names)
            } else {
                let (name, end) = match (toks.get(at + 1), toks.get(at + 2)) {
                    (Some((_, Tok::Word(word))), Some((_, Tok::Word(alias)))) if word == "as" => {
                        (Some(alias), at + 3)
                    }
                    _ => (prefix.last(), at + 1),
                };
                if let Some(name) = name.filter(|_| prefix.first().is_some_and(|p| p == ROOT)) {
                    names.insert(name.clone(), prefix.clone());
                }
                end
            };
            prefix.truncate(depth);
            end
        }
        Some((_, Tok::Open)) => {
            let mut i = at + 1;
            while let Some((_, t)) = toks.get(i) {
                match t {
                    Tok::Close => return i + 1,
                    Tok::Comma => i += 1,
                    _ => {
                        let next = bind_tree(toks, i, prefix, names);
                        i = next.max(i + 1);
                    }
                }
            }
            i
        }
        _ => at,
    }
}

/// The use-tree at `toks[at..]` under `prefix`; returns the index past it.
fn walk_tree(
    toks: &[(usize, Tok)],
    at: usize,
    prefix: &mut Vec<String>,
    found: &mut Vec<(usize, String)>,
) -> usize {
    match toks.get(at) {
        Some((line, Tok::Word(seg))) => {
            prefix.push(seg.clone());
            if banned(&prefix[1..]) {
                found.push((*line, prefix.join("::")));
            }
            let end = if toks.get(at + 1).is_some_and(|t| t.1 == Tok::Path) {
                walk_tree(toks, at + 2, prefix, found)
            } else {
                at + 1
            };
            prefix.pop();
            end
        }
        Some((_, Tok::Open)) => {
            let mut i = at + 1;
            while let Some((_, t)) = toks.get(i) {
                match t {
                    Tok::Close => return i + 1,
                    Tok::Comma => i += 1,
                    _ => {
                        let next = walk_tree(toks, i, prefix, found);
                        i = next.max(i + 1);
                    }
                }
            }
            i
        }
        _ => at,
    }
}

fn banned(path: &[String]) -> bool {
    match path {
        [first] => MODULES.contains(&first.as_str()) || ITEMS.contains(&first.as_str()),
        [first, second] => PAIRS.contains(&(first.as_str(), second.as_str())),
        _ => false,
    }
}

/// Words, `::`, braces and commas with their line; comments and string, char and raw-string literals left out.
fn tokens(src: &str) -> Vec<(usize, Tok)> {
    let mut out = Vec::new();
    let (mut line, mut chars) = (1, src.chars().peekable());
    while let Some(c) = chars.next() {
        let mut look = chars.clone();
        match (c, look.next(), look.next()) {
            ('\n', _, _) => line += 1,
            ('/', Some('/'), _) => skip_to(&mut chars, &mut line, "\n"),
            ('/', Some('*'), _) => skip_to(&mut chars, &mut line, "*/"),
            ('"', _, _) => skip_string(&mut chars, &mut line, 0),
            ('\'', Some('\\'), _) => skip_to(&mut chars, &mut line, "'"),
            ('\'', Some(_), Some('\'')) => {
                chars.nth(1);
            }
            (':', Some(':'), _) => {
                chars.next();
                out.push((line, Tok::Path));
            }
            ('{', _, _) => out.push((line, Tok::Open)),
            ('}', _, _) => out.push((line, Tok::Close)),
            (',', _, _) => out.push((line, Tok::Comma)),
            (c, _, _) if c.is_alphabetic() || c == '_' => {
                let mut word = String::from(c);
                while let Some(c) = chars.next_if(|c| c.is_alphanumeric() || *c == '_') {
                    word.push(c);
                }
                if matches!(word.as_str(), "r" | "br") {
                    let mut ahead = chars.clone();
                    let mut hashes = 0;
                    while ahead.next_if_eq(&'#').is_some() {
                        hashes += 1;
                    }
                    if ahead.next_if_eq(&'"').is_some() {
                        chars = ahead;
                        skip_string(&mut chars, &mut line, hashes);
                        continue;
                    }
                    // `r#name` is the identifier `name`, read next.
                    if hashes == 1 {
                        chars.next();
                        continue;
                    }
                }
                out.push((line, Tok::Word(word)));
            }
            _ => {}
        }
    }
    out
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Past the next `end` (counting lines).
fn skip_to(chars: &mut Chars<'_>, line: &mut usize, end: &str) {
    let mut tail = String::new();
    for c in chars.by_ref() {
        if c == '\n' {
            *line += 1;
        }
        tail.push(c);
        if tail.ends_with(end) {
            return;
        }
    }
}

/// Past a string literal's closing quote (and `hashes` `#` for a raw one), counting lines.
fn skip_string(chars: &mut Chars<'_>, line: &mut usize, hashes: usize) {
    while let Some(c) = chars.next() {
        match c {
            '\\' if hashes == 0 => {
                chars.next();
            }
            '\n' => *line += 1,
            '"' if (0..hashes).all(|_| chars.next_if_eq(&'#').is_some()) => return,
            _ => {}
        }
    }
}

fn scan_dir(dir: &std::path::Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("src is readable") {
        let path = entry.expect("an entry").path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        if path.is_dir() {
            if name != "tests" {
                scan_dir(&path, found);
            }
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            for (line, sdk_path) in scan(&std::fs::read_to_string(&path).expect("a source file")) {
                found.push(format!("{}:{line}: names `{sdk_path}`", path.display()));
            }
        }
    }
}

#[test]
fn the_source_names_no_sdk_wire_path() {
    let mut found = Vec::new();
    for krate in [
        env!("CARGO_MANIFEST_DIR"),
        concat!(env!("CARGO_MANIFEST_DIR"), "-plugin"),
    ] {
        scan_dir(&std::path::Path::new(krate).join("src"), &mut found);
    }
    assert!(
        found.is_empty(),
        "the typed interface hides the wire:\n{}",
        found.join("\n")
    );
}

/// An SDK module, or the SDK itself, brought in under a local name still names the wire through it.
#[test]
fn a_wire_path_through_an_imported_name_is_found() {
    for src in [
        "use busbar_plugin_sdk::host;\nfn f(_: host::HostFns) {}",
        "use busbar_plugin_sdk as sdk;\nuse sdk::records;",
    ] {
        assert!(!scan(src).is_empty(), "{src}");
    }
}

#[test]
fn the_typed_host_names_stay_allowed() {
    let src = "use busbar_plugin_sdk::host::{level, HostExt};\nfn f() { level::WARN; }";
    assert!(scan(src).is_empty());
}

/// A raw identifier opens no string: what follows it is still read.
#[test]
fn a_raw_identifier_hides_no_wire_path() {
    let src = "fn f() { let r#type = 1; busbar_plugin_sdk::records::x(); }";
    assert!(!scan(src).is_empty());
}

#[test]
fn a_raw_string_literal_names_no_wire_path() {
    let src = r##"fn f() { let s = r#"busbar_plugin_sdk::records"#; }"##;
    assert!(scan(src).is_empty());
}
