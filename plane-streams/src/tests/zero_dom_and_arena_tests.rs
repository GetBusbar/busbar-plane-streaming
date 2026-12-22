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

fn scan_use_group(stream: TokenStream, relative: &str, violations: &mut Vec<String>) {
    for token in stream {
        match token {
            TokenTree::Ident(ident) => {
                let name = ident.to_string();
                if FORBIDDEN_DOM_IDENTS.contains(&name.as_str()) {
                    violations.push(format!(
                        "{relative}:{}: serde_json::{name}",
                        ident.span().start().line
                    ));
                }
            }
            TokenTree::Group(group) => scan_use_group(group.stream(), relative, violations),
            _ => {}
        }
    }
}

fn scan_prod_tokens(stream: TokenStream, relative: &str, violations: &mut Vec<String>) {
    let tokens: Vec<_> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        if is_cfg_test_attr(&tokens, i) {
            i += 2;
            while matches!(tokens.get(i), Some(TokenTree::Punct(p)) if p.as_char() == '#')
                && matches!(tokens.get(i + 1), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket)
            {
                i += 2;
            }
            while i < tokens.len() {
                match &tokens[i] {
                    TokenTree::Punct(p) if p.as_char() == ';' => {
                        i += 1;
                        break;
                    }
                    TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        if let TokenTree::Ident(ident) = &tokens[i] {
            if ident == "serde_json" && is_path_sep(&tokens, i + 1) {
                match tokens.get(i + 3) {
                    Some(TokenTree::Ident(member)) => {
                        let name = member.to_string();
                        if FORBIDDEN_DOM_IDENTS.contains(&name.as_str()) {
                            violations.push(format!(
                                "{relative}:{}: serde_json::{name}",
                                member.span().start().line
                            ));
                        }
                    }
                    Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace => {
                        scan_use_group(group.stream(), relative, violations);
                    }
                    _ => {}
                }
            }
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
