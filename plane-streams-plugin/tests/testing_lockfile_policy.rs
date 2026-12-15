// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! Preventive lockfile floor checks for `testing/` harness dependencies so
//! remediated vulnerable versions (`tar`, `urllib3`) cannot regress.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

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
