// SPDX-License-Identifier: Apache-2.0
//! Shrinking baseline for the core / IR / dialect boundary.
use std::path::Path;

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
        let relative = path.strip_prefix(&src).unwrap().to_str().unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        let core = !relative.contains('/')
            && (matches!(
                name,
                "plane.rs" | "door.rs" | "config.rs" | "settings.rs" | "reply.rs" | "splice.rs"
            ) || name.starts_with("session"));
        let dialect = if relative.starts_with("dialect/") && relative != "dialect/mod.rs" {
            relative.split('/').nth(1)
        } else if relative.starts_with("codec/ir/codec/openai/") {
            Some("openai")
        } else if relative.starts_with("codec/ir/codec/gemini/") {
            Some("gemini")
        } else if relative == "codec/topology/twilio.rs" {
            Some("twilio")
        } else {
            None
        };
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let line = line.trim();
            let lower = line.to_ascii_lowercase();
            let code = !line.starts_with("//") && !line.is_empty();
            let violation = code
                && ((core
                    && ["openai", "gemini", "twilio"]
                        .iter()
                        .any(|word| lower.contains(word)))
                    || dialect.is_some_and(|own| {
                        lower.contains("use ")
                            && ["openai", "gemini", "twilio"]
                                .iter()
                                .any(|word| !own.contains(word) && lower.contains(word))
                    }));
            if violation {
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
