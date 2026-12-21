// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Compile-time Zero-Shadow-Crypto gate (Layer 1B).
//!
//! Fails compilation if any banned crypto or TLS crate enters this plugin via:
//! 1. Direct `[dependencies]` or `[build-dependencies]` in `Cargo.toml` (plus `[dev-dependencies]`
//!    when `BUSBAR_SHADOW_CRYPTO_INCLUDE_DEV=1`),
//! 2. Transitive normal/build dependency edges in the workspace `Cargo.lock`, or
//! 3. Production source imports under `src/**/*.rs` outside `#[cfg(test)]`.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const BANNED_CRYPTO: &[&str] = &[
    "rustls",
    "rustls-webpki",
    "tokio-rustls",
    "hyper-rustls",
    "ring",
    "aws-lc-rs",
    "aws-lc-sys",
    "aws-lc-fips-sys",
    "openssl",
    "openssl-sys",
    "native-tls",
    "boring",
    "boring-sys",
    "libsodium-sys",
    "sodiumoxide",
    "sha1",
    "sha2",
    "sha3",
    "md-5",
    "md5",
    "hmac",
    "aes",
    "aes-gcm",
    "chacha20",
    "chacha20poly1305",
    "cipher",
    "digest",
    "hkdf",
    "pbkdf2",
    "p256",
    "p384",
    "p521",
    "rsa",
    "ed25519",
    "ed25519-dalek",
    "curve25519-dalek",
    "x25519-dalek",
    "blake2",
    "blake3",
    "aead",
    "rcgen",
    "x509-parser",
    "str0m-aws-lc-rs",
    "str0m-rust-crypto",
    "str0m-openssl",
    "str0m-apple-crypto",
    "str0m-wincrypto",
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let pkg_name = env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME");
    let include_dev = env::var("BUSBAR_SHADOW_CRYPTO_INCLUDE_DEV").as_deref() == Ok("1");

    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-env-changed=BUSBAR_SHADOW_CRYPTO_INCLUDE_DEV");

    let manifest_path = manifest_dir.join("Cargo.toml");
    let manifest_text = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display()));
    let (ws_manifest, workspace_renames) = parse_workspace_dep_renames(&manifest_dir);
    if let Some(ws_path) = ws_manifest {
        println!("cargo:rerun-if-changed={}", ws_path.display());
    }
    let direct_deps = parse_manifest_deps(&manifest_text, include_dev, &workspace_renames);
    let dev_only_deps: BTreeSet<String> = if include_dev {
        BTreeSet::new()
    } else {
        parse_manifest_deps(&manifest_text, true, &workspace_renames)
            .difference(&direct_deps)
            .cloned()
            .collect()
    };

    for dep in &direct_deps {
        if is_banned(dep) {
            panic!(
                "ZERO-SHADOW-CRYPTO COMPILE GATE FAILURE: banned crate '{dep}' declared directly \
                 in {pkg_name}/Cargo.toml"
            );
        }
    }

    if let Some(lock_path) = find_lockfile(&manifest_dir) {
        println!("cargo:rerun-if-changed={}", lock_path.display());
        let lock_text = fs::read_to_string(&lock_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", lock_path.display()));
        check_lockfile_graph(&pkg_name, &direct_deps, &dev_only_deps, &lock_text);
    }

    let src_dir = manifest_dir.join("src");
    if src_dir.is_dir() {
        scan_source_tree(&src_dir);
    }
}

fn is_banned(crate_name: &str) -> bool {
    BANNED_CRYPTO.contains(&crate_name)
}

fn is_banned_ident(ident: &str) -> bool {
    BANNED_CRYPTO.iter().any(|c| {
        c.len() == ident.len()
            && c.bytes()
                .zip(ident.bytes())
                .all(|(a, b)| a == b || (a == b'-' && b == b'_'))
    })
}

fn find_lockfile(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    for _ in 0..5 {
        let current = dir?;
        let candidate = current.join("Cargo.lock");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = current.parent();
    }
    None
}

fn strip_toml_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_double && !in_single => return raw[..i].trim(),
            _ => {}
        }
        i += 1;
    }
    raw.trim()
}

fn split_toml_dotted(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if in_double {
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '.' => {
                    let seg = current.trim();
                    if !seg.is_empty() {
                        parts.push(seg.to_owned());
                    }
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
    }
    let seg = current.trim();
    if !seg.is_empty() {
        parts.push(seg.to_owned());
    }
    parts
}

fn split_toml_kv(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'=' if !in_double && !in_single => {
                return Some((line[..i].trim(), line[i + 1..].trim()));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_toml_string_literal(val: &str) -> Option<String> {
    let trimmed = val.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == '"' {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        None
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.find('\'').map(|end| rest[..end].to_owned())
    } else {
        None
    }
}

fn parse_inline_table(rhs: &str) -> Vec<(String, String)> {
    let trimmed = rhs.trim();
    let Some(after_open) = trimmed.strip_prefix('{') else {
        return Vec::new();
    };
    let inner = after_open.strip_suffix('}').unwrap_or(after_open);
    let bytes = inner.as_bytes();
    let mut entries = Vec::new();
    let mut start = 0;
    let mut in_double = false;
    let mut in_single = false;
    let mut depth = 0usize;
    let mut i = 0;
    while i <= bytes.len() {
        let at_end = i == bytes.len();
        let is_sep = !at_end && !in_double && !in_single && depth == 0 && bytes[i] == b',';
        if at_end || is_sep {
            let entry = inner[start..i].trim();
            if let Some((k, v)) = split_toml_kv(entry) {
                let parts = split_toml_dotted(k);
                let mut iter = parts.into_iter();
                if let (Some(key), None) = (iter.next(), iter.next()) {
                    entries.push((key, v.to_owned()));
                }
            }
            start = i + 1;
        } else {
            match bytes[i] {
                b'\\' if in_double => {
                    i += 2;
                    continue;
                }
                b'"' if !in_single => in_double = !in_double,
                b'\'' if !in_double => in_single = !in_single,
                b'[' | b'{' if !in_double && !in_single => depth += 1,
                b']' | b'}' if !in_double && !in_single => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        i += 1;
    }
    entries
}

fn dep_section_offset(path: &[String], include_dev: bool, workspace_only: bool) -> Option<usize> {
    if workspace_only {
        return (path.len() >= 2 && path[0] == "workspace" && path[1] == "dependencies")
            .then_some(2);
    }
    if let Some(first) = path.first().map(String::as_str) {
        if matches!(first, "dependencies" | "build-dependencies")
            || (include_dev && first == "dev-dependencies")
        {
            return Some(1);
        }
        if first == "target"
            && path.get(2).is_some_and(|s| {
                matches!(s.as_str(), "dependencies" | "build-dependencies")
                    || (include_dev && s == "dev-dependencies")
            })
        {
            return Some(3);
        }
    }
    None
}

fn parse_dep_entries(
    manifest: &str,
    include_dev: bool,
    workspace_only: bool,
) -> BTreeMap<(Vec<String>, String), (Option<String>, bool)> {
    let mut current_table: Vec<String> = Vec::new();
    let mut entries: BTreeMap<(Vec<String>, String), (Option<String>, bool)> = BTreeMap::new();

    for raw in manifest.lines() {
        let line = strip_toml_comment(raw);
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if line.starts_with("[[") {
                current_table.clear();
                continue;
            }
            let header = line[1..line.len() - 1].trim();
            current_table = split_toml_dotted(header);
            if let Some(dep_idx) = dep_section_offset(&current_table, include_dev, workspace_only) {
                if let Some(dep_key) = current_table.get(dep_idx) {
                    entries
                        .entry((current_table[..dep_idx].to_vec(), dep_key.clone()))
                        .or_insert((None, false));
                }
            }
            continue;
        }
        let Some((lhs, rhs)) = split_toml_kv(line) else {
            continue;
        };
        let lhs_parts = split_toml_dotted(lhs);
        if lhs_parts.is_empty() {
            continue;
        }
        let mut full_path = Vec::with_capacity(current_table.len() + lhs_parts.len());
        full_path.extend(current_table.iter().cloned());
        full_path.extend(lhs_parts);
        let Some(dep_idx) = dep_section_offset(&full_path, include_dev, workspace_only) else {
            continue;
        };
        let Some(dep_key) = full_path.get(dep_idx).cloned() else {
            continue;
        };
        let scope = full_path[..dep_idx].to_vec();
        let rest = &full_path[dep_idx + 1..];
        let state = entries.entry((scope, dep_key)).or_insert((None, false));
        match rest {
            [] => {
                for (k, v) in parse_inline_table(rhs) {
                    match k.as_str() {
                        "package" => {
                            if let Some(pkg) = parse_toml_string_literal(&v) {
                                state.0 = Some(pkg);
                            }
                        }
                        "workspace" if v == "true" => {
                            state.1 = true;
                        }
                        _ => {}
                    }
                }
            }
            [sub] if sub == "package" => {
                if let Some(pkg) = parse_toml_string_literal(rhs) {
                    state.0 = Some(pkg);
                }
            }
            [sub] if sub == "workspace" && rhs.trim() == "true" => {
                state.1 = true;
            }
            _ => {}
        }
    }
    entries
}

fn parse_workspace_dep_renames(manifest_dir: &Path) -> (Option<PathBuf>, BTreeMap<String, String>) {
    let mut dir = manifest_dir.parent();
    for _ in 0..5 {
        let Some(cur) = dir else {
            break;
        };
        let candidate = cur.join("Cargo.toml");
        if candidate.is_file() {
            if let Ok(text) = fs::read_to_string(&candidate) {
                if text.lines().any(|l| strip_toml_comment(l) == "[workspace]") {
                    let mut renames = BTreeMap::new();
                    for ((_, dep_key), (pkg, _)) in parse_dep_entries(&text, false, true) {
                        if let Some(real_pkg) = pkg {
                            renames.insert(dep_key, real_pkg);
                        }
                    }
                    return (Some(candidate), renames);
                }
            }
        }
        dir = cur.parent();
    }
    (None, BTreeMap::new())
}

fn parse_manifest_deps(
    manifest: &str,
    include_dev: bool,
    workspace_renames: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    for ((_, dep_key), (pkg, uses_workspace)) in parse_dep_entries(manifest, include_dev, false) {
        let resolved = match pkg {
            Some(real_pkg) => real_pkg,
            None if uses_workspace => workspace_renames.get(&dep_key).cloned().unwrap_or(dep_key),
            None => dep_key,
        };
        deps.insert(resolved);
    }
    deps
}

fn parse_lockfile_adj(lock_text: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut current_name: Option<String> = None;
    let mut in_deps = false;

    for raw_line in lock_text.lines() {
        let line = raw_line.trim();
        if line == "[[package]]" {
            current_name = None;
            in_deps = false;
            continue;
        }
        if current_name.is_none() {
            current_name = line
                .strip_prefix("name = \"")
                .and_then(|rest| rest.find('"').map(|end| rest[..end].to_owned()));
            continue;
        }
        if let Some(rest) = line.strip_prefix("dependencies = [") {
            if let Some(pkg) = current_name.as_ref() {
                let entry = adj.entry(pkg.clone()).or_default();
                for item in rest.split('"').skip(1).step_by(2) {
                    if let Some(dep_name) = item.split_whitespace().next() {
                        entry.insert(dep_name.to_owned());
                    }
                }
            }
            in_deps = !rest.contains(']');
            continue;
        }
        if in_deps {
            if let Some(pkg) = current_name.as_ref() {
                let entry = adj.entry(pkg.clone()).or_default();
                for item in line.split('"').skip(1).step_by(2) {
                    if let Some(dep_name) = item.split_whitespace().next() {
                        entry.insert(dep_name.to_owned());
                    }
                }
            }
            if line.contains(']') {
                in_deps = false;
            }
        }
    }
    adj
}

fn check_lockfile_graph(
    pkg_name: &str,
    direct_deps: &BTreeSet<String>,
    dev_only_deps: &BTreeSet<String>,
    lock_text: &str,
) {
    let adj = parse_lockfile_adj(lock_text);
    let mut visited = BTreeSet::new();
    let mut parent: BTreeMap<String, String> = BTreeMap::new();
    let mut queue = VecDeque::new();

    for dep in direct_deps {
        if visited.insert(dep.clone()) {
            parent.insert(dep.clone(), pkg_name.to_owned());
            queue.push_back(dep.clone());
        }
    }
    if let Some(lock_deps) = adj.get(pkg_name) {
        for dep in lock_deps {
            if !dev_only_deps.contains(dep) && visited.insert(dep.clone()) {
                parent.insert(dep.clone(), pkg_name.to_owned());
                queue.push_back(dep.clone());
            }
        }
    }

    while let Some(cur) = queue.pop_front() {
        if is_banned(&cur) {
            let mut chain = vec![cur.clone()];
            let mut node = cur.as_str();
            while let Some(prev) = parent.get(node) {
                chain.push(prev.clone());
                node = prev.as_str();
            }
            chain.reverse();
            panic!(
                "ZERO-SHADOW-CRYPTO COMPILE GATE FAILURE: banned crate '{cur}' reachable via {}",
                chain.join(" -> ")
            );
        }
        if let Some(neighbors) = adj.get(&cur) {
            for next in neighbors {
                if visited.insert(next.clone()) {
                    parent.insert(next.clone(), cur.clone());
                    queue.push_back(next.clone());
                }
            }
        }
    }
}

fn scan_source_tree(dir: &Path) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            scan_source_tree(&path);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            scan_source_file(&path);
        }
    }
}

fn strip_comments_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_str = false;
    while let Some(ch) = chars.next() {
        if !in_str && ch == '/' && chars.peek() == Some(&'/') {
            break;
        }
        if ch == '"' {
            in_str = !in_str;
            out.push(' ');
            continue;
        }
        if in_str {
            if ch == '\\' {
                let _ = chars.next();
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn scan_source_file(path: &Path) {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let mut pending_cfg_test = false;
    let mut skip_brace_depth: usize = 0;

    for (idx, raw_line) in text.lines().enumerate() {
        let code = strip_comments_and_strings(raw_line);
        let trimmed = code.trim();
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();

        if skip_brace_depth > 0 {
            for ch in code.chars() {
                if ch == '{' {
                    skip_brace_depth += 1;
                } else if ch == '}' {
                    skip_brace_depth = skip_brace_depth.saturating_sub(1);
                }
            }
            continue;
        }

        if compact.starts_with("#[cfg(test)]") || compact.starts_with("#[cfg(all(test,") {
            pending_cfg_test = true;
            continue;
        }

        if pending_cfg_test {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let opens = code.chars().filter(|&c| c == '{').count();
            let closes = code.chars().filter(|&c| c == '}').count();
            if opens > 0 {
                pending_cfg_test = false;
                skip_brace_depth = opens.saturating_sub(closes);
                continue;
            }
            if trimmed.ends_with(';') {
                pending_cfg_test = false;
            }
            continue;
        }

        if let Some(ident) = find_banned_import_in_code(&code) {
            panic!(
                "ZERO-SHADOW-CRYPTO COMPILE GATE FAILURE: banned crate import '{ident}' in {}:{}",
                path.display(),
                idx + 1
            );
        }
    }
}

fn find_banned_import_in_code(code: &str) -> Option<String> {
    let trimmed = code.trim();
    if let Some(rest) = trimmed.strip_prefix("extern crate ") {
        let ident: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !ident.is_empty() && is_banned_ident(&ident) {
            return Some(ident);
        }
    }

    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code[start..i];
            let followed_by_colons =
                i + 1 < bytes.len() && bytes[i] == b':' && bytes[i + 1] == b':';
            if followed_by_colons && is_banned_ident(ident) {
                let before = code[..start].trim_end();
                let preceded_by_path_sep = before.ends_with("::") || before.ends_with('.');
                let is_root_path = before.ends_with("use ::")
                    || before.ends_with("pub use ::")
                    || before.ends_with("pub(crate) use ::");
                if !preceded_by_path_sep || is_root_path {
                    return Some(ident.to_owned());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}
