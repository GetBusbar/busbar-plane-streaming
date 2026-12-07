// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Unsafe lock (LR-168, LR-187): `unsafe_code` is forbidden in every package of this workspace
//! (`[workspace.lints.rust] unsafe_code = "forbid"`, taken by each member with `[lints] workspace = true`)
//! and in every crate root, including its doctests (`#![forbid(unsafe_code)]` and
//! `#![doc(test(attr(forbid(unsafe_code))))]`). A crate root is a member's `src/lib.rs`, `src/main.rs`,
//! `src/bin/*.rs`, `build.rs`, and every `path = ...` a `[lib]`, `[[bin]]` or `[[example]]` table names.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The `key = value` lines of every TOML table whose header is one of `headers`, comments and blank lines
/// dropped, whitespace normalised.
fn tables(text: &str, headers: &[&str]) -> Vec<String> {
    let mut rows = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            inside = headers.contains(&line);
            continue;
        }
        if inside && !line.is_empty() {
            rows.push(line.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    }
    rows
}

fn members() -> Vec<String> {
    let text = read(&root().join("Cargo.toml"));
    let start = text.find("members = [").expect("workspace members list");
    let rest = &text[start + "members = [".len()..];
    let end = rest.find(']').expect("end of workspace members list");
    rest[..end]
        .split(',')
        .map(|m| m.trim().trim_matches('"').to_string())
        .filter(|m| !m.is_empty())
        .collect()
}

fn crate_roots(member: &str) -> Vec<PathBuf> {
    let dir = root().join(member);
    let src = dir.join("src");
    let mut roots: Vec<PathBuf> = [
        src.join("lib.rs"),
        src.join("main.rs"),
        dir.join("build.rs"),
    ]
    .into_iter()
    .filter(|p| p.is_file())
    .collect();
    if let Ok(bins) = std::fs::read_dir(src.join("bin")) {
        roots.extend(
            bins.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "rs")),
        );
    }
    let manifest = read(&dir.join("Cargo.toml"));
    for row in tables(&manifest, &["[lib]", "[[bin]]", "[[example]]"]) {
        if let Some(path) = row.strip_prefix("path = ") {
            roots.push(dir.join(path.trim_matches('"')));
        }
    }
    roots.sort();
    roots.dedup_by(|a, b| a.canonicalize().ok() == b.canonicalize().ok());
    roots
}

#[test]
fn workspace_forbids_unsafe_code() {
    let text = read(&root().join("Cargo.toml"));
    let rows = tables(&text, &["[workspace.lints.rust]"]);
    assert!(
        rows.iter().any(|r| r == "unsafe_code = \"forbid\""),
        "Cargo.toml [workspace.lints.rust] must set unsafe_code = \"forbid\"; found {rows:?}"
    );
    let members = members();
    assert!(!members.is_empty(), "no workspace members found");
    for member in members {
        let rows = tables(
            &read(&root().join(&member).join("Cargo.toml")),
            &["[lints]"],
        );
        assert!(
            rows.iter().any(|r| r == "workspace = true"),
            "{member}/Cargo.toml must carry [lints] workspace = true; found {rows:?}"
        );
    }
}

#[test]
fn every_crate_root_forbids_unsafe_code() {
    let mut checked = 0;
    for member in members() {
        for path in crate_roots(&member) {
            let text = read(&path);
            for attr in [
                "#![forbid(unsafe_code)]",
                "#![doc(test(attr(forbid(unsafe_code))))]",
            ] {
                assert!(
                    text.lines().any(|l| l.trim() == attr),
                    "{} must carry {attr}",
                    path.display()
                );
            }
            // The forbid is the root's whole word on unsafe_code: nothing in it relaxes the lint.
            for relaxer in [
                "allow(unsafe_code)",
                "warn(unsafe_code)",
                "deny(unsafe_code)",
                "expect(unsafe_code)",
            ] {
                assert!(
                    !text.contains(relaxer),
                    "{} must not carry {relaxer}: unsafe_code is forbidden",
                    path.display()
                );
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "no crate root found");
}
