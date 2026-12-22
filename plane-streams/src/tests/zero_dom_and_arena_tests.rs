// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Regression guards for zero production `serde_json::Value`/`Map` DOM paths and arena reuse in
//! `OpenAiRealtimeCodec::meter_head_in`.

use std::path::{Path, PathBuf};

use bumpalo::Bump;
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};

use crate::codec::ir::codec::{DuplexReader, Metered, OpenAiRealtimeCodec};

const FORBIDDEN_DOM_IDENTS: &[&str] = &["Value", "Map", "json", "to_value", "from_value"];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read src dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            out.push(path);
        }
    }
}

fn is_cfg_test_attr(tokens: &[TokenTree], index: usize) -> bool {
    let Some(TokenTree::Punct(hash)) = tokens.get(index) else {
        return false;
    };
    if hash.as_char() != '#' {
        return false;
    }
    let Some(TokenTree::Group(bracket)) = tokens.get(index + 1) else {
        return false;
    };
    if bracket.delimiter() != Delimiter::Bracket {
        return false;
    }
    let inner: Vec<_> = bracket.stream().into_iter().collect();
    let [TokenTree::Ident(cfg), TokenTree::Group(paren)] = inner.as_slice() else {
        return false;
    };
    if cfg != "cfg" || paren.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let arg: Vec<_> = paren.stream().into_iter().collect();
    matches!(arg.as_slice(), [TokenTree::Ident(test)] if test == "test")
}

fn is_path_sep(tokens: &[TokenTree], index: usize) -> bool {
    matches!(
        tokens.get(index..index + 2),
        Some([TokenTree::Punct(a), TokenTree::Punct(b)])
            if a.as_char() == ':' && a.spacing() == Spacing::Joint && b.as_char() == ':'
    )
}

/// The words that start an item or a `let`: a comma never ends one of these.
const ITEM_WORDS: &[&str] = &[
    "async",
    "const",
    "enum",
    "extern",
    "fn",
    "impl",
    "let",
    "macro_rules",
    "mod",
    "static",
    "struct",
    "trait",
    "type",
    "union",
    "unsafe",
    "use",
];

fn is_ident(tokens: &[TokenTree], index: usize, word: &str) -> bool {
    matches!(tokens.get(index), Some(TokenTree::Ident(ident)) if ident == word)
}

fn is_group(tokens: &[TokenTree], index: usize, delimiter: Delimiter) -> bool {
    matches!(tokens.get(index), Some(TokenTree::Group(g)) if g.delimiter() == delimiter)
}

/// The index past the one item, field, variant, arm or statement that starts at `start`, its other
/// attributes included.
fn gated_end(tokens: &[TokenTree], start: usize) -> usize {
    let mut i = start;
    while matches!(tokens.get(i), Some(TokenTree::Punct(p)) if p.as_char() == '#')
        && is_group(tokens, i + 1, Delimiter::Bracket)
    {
        i += 2;
    }
    let mut head = i;
    if is_ident(tokens, head, "pub") {
        head += 1;
        if is_group(tokens, head, Delimiter::Parenthesis) {
            head += 1;
        }
    }
    let is_item = ITEM_WORDS.iter().any(|word| is_ident(tokens, head, word));
    let mut angles = 0usize;
    let mut last = ' ';
    while let Some(token) = tokens.get(i) {
        i += 1;
        let mut punct = ' ';
        match token {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => break,
            TokenTree::Punct(p) => {
                punct = p.as_char();
                match punct {
                    ';' => break,
                    ',' if !is_item && angles == 0 => break,
                    '<' => angles += 1,
                    // An arm's `=>` closes whatever its guard compared.
                    '>' if last == '=' => angles = 0,
                    '>' if last != '-' => angles = angles.saturating_sub(1),
                    _ => {}
                }
            }
            _ => {}
        }
        last = punct;
    }
    i
}

fn push_violation(token: &TokenTree, name: &str, relative: &str, violations: &mut Vec<String>) {
    violations.push(format!(
        "{relative}:{}: serde_json::{name}",
        token.span().start().line
    ));
}

/// Flags every DOM name, glob and new name for the crate in a brace group of a `serde_json` import.
fn scan_use_group(stream: TokenStream, relative: &str, violations: &mut Vec<String>) {
    let tokens: Vec<_> = stream.into_iter().collect();
    for (i, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Ident(ident) => {
                let name = ident.to_string();
                let renames_crate = name == "self" && is_ident(&tokens, i + 1, "as");
                if renames_crate || FORBIDDEN_DOM_IDENTS.contains(&name.as_str()) {
                    push_violation(token, &name, relative, violations);
                }
            }
            TokenTree::Punct(p) if p.as_char() == '*' => {
                push_violation(token, "*", relative, violations);
            }
            TokenTree::Group(group) => scan_use_group(group.stream(), relative, violations),
            _ => {}
        }
    }
}

/// Flags what the path starting at the `serde_json` token `root` reaches the DOM by: a DOM name in
/// any segment, a glob, or a new name for the crate.
fn scan_dom_path(tokens: &[TokenTree], root: usize, relative: &str, violations: &mut Vec<String>) {
    let mut at = root + 1;
    if is_ident(tokens, at, "as") {
        push_violation(&tokens[at], "self", relative, violations);
    }
    while is_path_sep(tokens, at) {
        at += 2;
        let Some(token) = tokens.get(at) else {
            return;
        };
        match token {
            TokenTree::Ident(segment) => {
                let name = segment.to_string();
                if FORBIDDEN_DOM_IDENTS.contains(&name.as_str()) {
                    push_violation(token, &name, relative, violations);
                }
                at += 1;
            }
            TokenTree::Punct(p) if p.as_char() == '*' => {
                push_violation(token, "*", relative, violations);
                return;
            }
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                scan_use_group(group.stream(), relative, violations);
                return;
            }
            _ => return,
        }
    }
}

fn scan_prod_tokens(stream: TokenStream, relative: &str, violations: &mut Vec<String>) {
    let tokens: Vec<_> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        if is_cfg_test_attr(&tokens, i) {
            i = gated_end(&tokens, i + 2);
            continue;
        }
        if is_ident(&tokens, i, "serde_json") {
            scan_dom_path(&tokens, i, relative, violations);
        }
        if let TokenTree::Group(group) = &tokens[i] {
            scan_prod_tokens(group.stream(), relative, violations);
        }
        i += 1;
    }
}

#[test]
fn no_production_serde_json_value_or_map_dom() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src, &mut files);
    assert!(!files.is_empty());

    let mut violations = Vec::new();
    for path in files {
        let relative = path
            .strip_prefix(&src)
            .expect("strip src")
            .to_str()
            .expect("utf8 path")
            .replace(std::path::MAIN_SEPARATOR, "/");
        let source = std::fs::read_to_string(&path).expect("read source");
        let tokens: TokenStream = source
            .parse()
            .unwrap_or_else(|err| panic!("{relative}: {err}"));
        scan_prod_tokens(tokens, &relative, &mut violations);
    }
    assert!(
        violations.is_empty(),
        "production sources must not construct serde_json Value/Map DOMs:\n{}",
        violations.join("\n")
    );
}

fn violations_in(src: &str) -> Vec<String> {
    let tokens: TokenStream = src.parse().unwrap_or_else(|err| panic!("{src}: {err}"));
    let mut violations = Vec::new();
    scan_prod_tokens(tokens, "fixture.rs", &mut violations);
    violations
}

/// `#[cfg(test)]` exempts the one item, field, variant or arm it is on, not its siblings.
#[test]
fn a_test_only_member_does_not_hide_the_production_member_after_it() {
    for src in [
        "struct S { #[cfg(test)] n: usize, v: serde_json::Value }",
        "enum E { #[cfg(test)] A(u8), B(serde_json::Value) }",
        "fn f(x: u8) { match x { #[cfg(test)] 0 => a(), _ => serde_json::to_value(1), } }",
    ] {
        let found = violations_in(src);
        assert_eq!(found.len(), 1, "{src}: {found:?}");
    }
    let exempt = violations_in("#[cfg(test)] fn t() { serde_json::to_value(1); } fn p() {}");
    assert!(exempt.is_empty(), "{exempt:?}");
}

/// The DOM is found through its defining modules, a glob or a renamed crate as well.
#[test]
fn a_dom_named_through_a_module_a_glob_or_a_rename_is_found() {
    for src in [
        "type A = serde_json::value::Value;",
        "type B = serde_json::map::Map<String, u8>;",
        "fn f() { serde_json::value::to_value(1); }",
        "use serde_json::*;",
        "use serde_json as sj;",
        "use serde_json::{self as sj};",
    ] {
        assert!(!violations_in(src).is_empty(), "{src}");
    }
    let raw = violations_in("use serde_json::value::RawValue;");
    assert!(raw.is_empty(), "raw spans build no DOM: {raw:?}");
}

#[test]
fn openai_meter_head_in_reuses_caller_arena() {
    let frame = br#"{"type":"response.done","response":{"id":"r1","status":"completed","usage":{"input_tokens":12,"output_tokens":7,"total_tokens":19,"input_token_details":{"text_tokens":12,"audio_tokens":0},"output_token_details":{"text_tokens":7,"audio_tokens":0}}}}"#;
    let head_arena = Bump::new();
    let head = OpenAiRealtimeCodec::provider_head(frame, &head_arena);
    let mut out = Vec::<Metered>::new();
    let meter_arena = Bump::new();
    assert_eq!(meter_arena.allocated_bytes(), 0);
    OpenAiRealtimeCodec.meter_head_in(head.as_ref(), frame, &mut out, &meter_arena);
    assert_eq!(out.len(), 1);
    assert!(
        meter_arena.allocated_bytes() > 0,
        "OpenAiRealtimeCodec::meter_head_in must allocate into the caller-provided arena"
    );
}
