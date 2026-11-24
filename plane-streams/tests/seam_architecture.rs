// SPDX-License-Identifier: Apache-2.0
//! Shrinking baseline for the core / IR / dialect boundary.
use proc_macro2::{Spacing, TokenStream, TokenTree};
use std::collections::BTreeSet;
use std::path::Path;

const DIALECTS: [&str; 3] = ["openai", "gemini", "twilio"];

fn dialect(relative: &str) -> Option<&str> {
    if relative.starts_with("ir/") {
        // Shared IR has no dialect whose wire types it may import.
        Some("")
    } else if relative == "codec/ir/codec/mod.rs" || relative.starts_with("codec/ir/codec/openai/")
    {
        Some("openai")
    } else if relative.starts_with("codec/ir/codec/gemini/") {
        Some("gemini")
    } else if relative == "codec/topology/twilio.rs" {
        Some("twilio")
    } else {
        Some(relative.strip_prefix("dialect/")?.split_once('/')?.0)
    }
}

fn path_separator(tokens: &[TokenTree]) -> bool {
    matches!(tokens, [TokenTree::Punct(a), TokenTree::Punct(b)]
        if a.as_char() == ':' && a.spacing() == Spacing::Joint && b.as_char() == ':')
}

/// Check imports (including nested use trees) and qualified references in ordinary code and macros.
/// Tokenization keeps comments and string contents out of dependency names.
fn foreign_paths(tokens: TokenStream, own: &str, mut in_use: bool, lines: &mut BTreeSet<usize>) {
    let tokens: Vec<_> = tokens.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => foreign_paths(group.stream(), own, in_use, lines),
            TokenTree::Punct(p) if p.as_char() == ';' => in_use = false,
            TokenTree::Ident(ident) => {
                if ident == "use" {
                    in_use = true;
                    continue;
                }
                let after = &tokens[index + 1..];
                let qualified = path_separator(&tokens[index.saturating_sub(2)..index])
                    || after.get(..2).is_some_and(path_separator);
                if in_use || qualified {
                    let name = ident.to_string().to_ascii_lowercase();
                    if DIALECTS
                        .iter()
                        .any(|&other| !own.contains(other) && name.contains(other))
                    {
                        lines.insert(ident.span().start().line);
                    }
                }
            }
            _ => {}
        }
    }
}

fn sources(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("source directory") {
        let path = entry.expect("source entry").path();
        if path.is_dir() {
            sources(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn seam_architecture_has_no_new_or_stale_violations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = root.join("src");
    let mut files = Vec::new();
    sources(&src, &mut files);
    let mut actual = Vec::new();
    for path in files {
        let relative = path
            .strip_prefix(&src)
            .unwrap()
            .to_str()
            .unwrap()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let name = path.file_name().unwrap().to_str().unwrap();
        let core = !relative.contains('/')
            && (matches!(
                name,
                "plane.rs" | "door.rs" | "config.rs" | "settings.rs" | "reply.rs" | "splice.rs"
            ) || name.starts_with("session"));
        let source = std::fs::read_to_string(&path).unwrap();
        let mut dialect_lines = BTreeSet::new();
        if let Some(own) = dialect(&relative) {
            let tokens = source
                .parse()
                .unwrap_or_else(|err| panic!("{relative}: {err}"));
            foreign_paths(tokens, own, false, &mut dialect_lines);
        }
        for (index, line) in source.lines().enumerate() {
            let line = line.trim();
            let lower = line.to_ascii_lowercase();
            let core_violation =
                core && !line.starts_with("//") && DIALECTS.iter().any(|word| lower.contains(word));
            if core_violation || dialect_lines.contains(&(index + 1)) {
                actual.push(format!("{relative}\t{line}"));
            }
        }
    }
    actual.sort();
    let mut known: Vec<_> = include_str!("seam_known_violations.tsv")
        .lines()
        .map(str::to_owned)
        .collect();
    known.sort();
    assert_eq!(
        actual, known,
        "new violations are forbidden; remove fixed violations from the baseline"
    );
}

#[test]
fn openai_implementation_and_qualified_sibling_paths_are_guarded() {
    let own = dialect("codec/ir/codec/mod.rs").expect("production OpenAI codec");
    let source = r#"pub mod gemini;
use crate::codec::{
    gemini::GeminiLiveCodec as Other,
};
fn example() {
    super::twilio::read();
    emit!(crate::dialect::
        gemini_live::write());
    let _ = "gemini::ignored";
    // super::twilio::ignored();
    openai_realtime::read();
}"#;
    let mut lines = BTreeSet::new();
    foreign_paths(source.parse().unwrap(), own, false, &mut lines);
    assert_eq!(lines, BTreeSet::from([3, 6, 8]));
}

#[test]
fn shared_ir_cannot_reference_any_dialect() {
    let own = dialect("ir/event.rs").expect("shared IR");
    let source = "use crate::codec::ir::codec::openai_wire::RESPONSE_DONE;
use crate::dialect::gemini_live;
use crate::codec::topology::twilio;";
    let mut lines = BTreeSet::new();
    foreign_paths(source.parse().unwrap(), own, false, &mut lines);
    assert_eq!(lines, BTreeSet::from([1, 2, 3]));
}

#[test]
fn gemini_can_reference_its_own_wire_module() {
    let own = dialect("codec/ir/codec/gemini/mod.rs").expect("production Gemini codec");
    let source = r#"use super::openai_wire as foreign;
use crate::codec::ir::codec::{openai_wire::RESPONSE_DONE, DuplexReader};
fn example() {
    crate::codec::ir::codec::openai_wire::RESPONSE_DONE;
    self::wire::USAGE_METADATA;
}"#;
    let mut lines = BTreeSet::new();
    foreign_paths(source.parse().unwrap(), own, false, &mut lines);
    assert_eq!(lines, BTreeSet::from([1, 2, 4]));
}

/// The production OpenAI Realtime writer is the translated-audio append alone. Whole-event
/// reconstruction (`up`/`down`) has no production caller, so it is compiled for tests only.
#[test]
fn the_production_openai_writer_is_the_audio_append_alone() {
    let source = include_str!("../src/dialect/openai_realtime/write.rs");
    let public: Vec<&str> = source
        .lines()
        .filter_map(|line| line.strip_prefix("pub fn "))
        .map(|rest| rest.split(['(', '<']).next().unwrap_or(rest))
        .collect();
    assert_eq!(
        public,
        ["append_audio"],
        "a writer only tests call ships in product src"
    );
    assert!(
        source.contains("#[cfg(test)]\nmod reconstruct;"),
        "the reconstruction writer is compiled for tests only"
    );
}
