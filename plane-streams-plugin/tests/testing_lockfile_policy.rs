// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Preventive lockfile floor checks for `testing/` harness dependencies so
//! remediated vulnerable versions (`tar`, `urllib3`) cannot regress, and checks of the
//! dependency gate each crate's `build.rs` runs over its lockfile and sources.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn parse_semver(raw: &str) -> (u64, u64, u64) {
    let core = raw.split('-').next().unwrap_or(raw);
    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("invalid major version in `{raw}`"));
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("invalid minor version in `{raw}`"));
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    (major, minor, patch)
}

#[test]
fn agents_sdk_lockfile_pins_patched_tar() {
    const MIN_TAR: (u64, u64, u64) = (8, 1, 8);
    let path = repo_root().join("testing/voice-capture/agents-sdk/package-lock.json");
    let text = read(&path);
    let mut found = 0usize;
    let mut in_tar_entry = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if (trimmed == "\"node_modules/tar\": {" || trimmed.ends_with("/node_modules/tar\": {"))
            && !in_tar_entry
        {
            in_tar_entry = true;
            continue;
        }
        if in_tar_entry {
            if let Some(rest) = trimmed.strip_prefix("\"version\": \"") {
                let ver = rest.trim_end_matches(',').trim_end_matches('"');
                let parsed = parse_semver(ver);
                assert!(
                    parsed >= MIN_TAR,
                    "{} pins vulnerable tar `{ver}` (minimum required: {}.{}.{})",
                    path.display(),
                    MIN_TAR.0,
                    MIN_TAR.1,
                    MIN_TAR.2,
                );
                found += 1;
                in_tar_entry = false;
            } else if trimmed == "}" || trimmed == "}," {
                panic!("{} has tar entry without a version field", path.display());
            }
        }
    }
    assert!(
        found > 0,
        "expected at least one resolved node_modules/tar entry in {}",
        path.display()
    );
}

#[test]
fn own_streams_lockfile_pins_patched_urllib3() {
    const MIN_URLLIB3: (u64, u64, u64) = (2, 8, 1);
    let path = repo_root().join("testing/conformance/own-streams/requirements.lock");
    let text = read(&path);
    let mut found = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("urllib3==") {
            let ver = rest.split_whitespace().next().unwrap_or("");
            let parsed = parse_semver(ver);
            assert!(
                parsed >= MIN_URLLIB3,
                "{} pins vulnerable urllib3 `{ver}` (minimum required: {}.{}.{})",
                path.display(),
                MIN_URLLIB3.0,
                MIN_URLLIB3.1,
                MIN_URLLIB3.2,
            );
            found += 1;
        }
    }
    assert!(found > 0, "expected urllib3 pin in {}", path.display());
}

/// Each crate's build script, compiled once so it can be run over fixture crates.
fn gates() -> &'static [(&'static str, PathBuf)] {
    static GATES: OnceLock<Vec<(&'static str, PathBuf)>> = OnceLock::new();
    GATES.get_or_init(|| {
        let out = Path::new(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(out).expect("the test scratch directory");
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        ["plane-streams", "plane-streams-plugin"]
            .into_iter()
            .map(|krate| {
                let gate = out.join(format!("{krate}-gate-{}", std::process::id()));
                let built = Command::new(&rustc)
                    .args(["--edition", "2021", "--crate-name", "crypto_gate", "-o"])
                    .arg(&gate)
                    .arg(repo_root().join(krate).join("build.rs"))
                    .output()
                    .expect("run rustc");
                assert!(
                    built.status.success(),
                    "{krate}/build.rs does not compile: {}",
                    String::from_utf8_lossy(&built.stderr)
                );
                (krate, gate)
            })
            .collect()
    })
}

/// Whether `gate` lets a crate whose `src/lib.rs` is `lib` build, with or without a `Cargo.lock`.
fn gate_accepts(gate: &Path, lib: &str, lockfile: bool) -> bool {
    static FIXTURES: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "crypto-gate-{}-{}",
        std::process::id(),
        FIXTURES.fetch_add(1, Ordering::Relaxed)
    ));
    // Nested past the gate's five-directory walk: it finds no file but the fixture's own.
    let dir = root.join("a/b/c/d/e/fixture");
    std::fs::create_dir_all(dir.join("src")).expect("fixture directories");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"gate-fixture\"\nversion = \"0.0.0\"\n",
    )
    .expect("fixture manifest");
    if lockfile {
        std::fs::write(
            dir.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"gate-fixture\"\nversion = \"0.0.0\"\n",
        )
        .expect("fixture lockfile");
    }
    std::fs::write(dir.join("src/lib.rs"), lib).expect("fixture source");
    let ran = Command::new(gate)
        .env("CARGO_MANIFEST_DIR", &dir)
        .env("CARGO_PKG_NAME", "gate-fixture")
        .env_remove("BUSBAR_SHADOW_CRYPTO_INCLUDE_DEV")
        .output();
    std::fs::remove_dir_all(&root).expect("clean fixture");
    ran.expect("run the gate").status.success()
}

/// The sources either crate's gate judges other than `accepted`.
fn misjudged(sources: &[&str], accepted: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    for (krate, gate) in gates() {
        for source in sources {
            if gate_accepts(gate, source, true) != accepted {
                wrong.push(format!("{krate}: {source}"));
            }
        }
    }
    wrong
}

/// The transitive check reads the lockfile, so a crate without one is not checked: the gate fails.
#[test]
fn the_crypto_gate_fails_closed_without_a_lockfile() {
    for (krate, gate) in gates() {
        assert!(
            gate_accepts(gate, "", true),
            "{krate}: a clean crate with its lockfile builds"
        );
        assert!(
            !gate_accepts(gate, "", false),
            "{krate}: a missing Cargo.lock skips the dependency graph check"
        );
    }
}

/// `#[cfg(test)]` exempts the one item or field it is on, never the production code after it.
#[test]
fn the_crypto_gate_resumes_after_a_test_only_item_or_field() {
    let exempt = "#[cfg(test)]\nmod t {\n    fn p() { ring::x(); }\n}\nfn q() {}\n";
    assert_eq!(misjudged(&[exempt], true), Vec::<String>::new());
    let banned = [
        "#[cfg(test)] mod t;\nfn p() { ring::x(); }\n",
        "struct S {\n#[cfg(test)]\na: u8,\n}\nimpl S { fn p() { ring::x(); } }\n",
    ];
    assert_eq!(misjudged(&banned, false), Vec::<String>::new());
}

/// A banned crate imported whole, renamed, grouped or re-exported is still imported; a module of
/// this crate that shares its name is not it.
#[test]
fn the_crypto_gate_reads_every_form_of_import() {
    assert_eq!(
        misjudged(&["use crate::x::digest;\n"], true),
        Vec::<String>::new()
    );
    let banned = [
        "use ring as r;\n",
        "use ring;\n",
        "use {ring as r, sha2 as s};\n",
        "pub extern crate ring as r;\n",
    ];
    assert_eq!(misjudged(&banned, false), Vec::<String>::new());
}

/// A path from the extern prelude names the crate wherever it is written, not only in a `use`.
#[test]
fn the_crypto_gate_reads_global_paths_in_expressions_and_types() {
    let own = [
        "fn f() { crate::digest::x(); }\n",
        "fn f() { <T as X>::digest::y(); }\n",
    ];
    assert_eq!(misjudged(&own, true), Vec::<String>::new());
    let banned = [
        "fn f() { let d = ::ring::digest::digest(a, b); }\n",
        "fn f(v: Vec<::sha2::Sha256>) {}\n",
    ];
    assert_eq!(misjudged(&banned, false), Vec::<String>::new());
}
