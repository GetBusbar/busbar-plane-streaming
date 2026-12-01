//! Owner scope (30 Nov): our own tests are origin `ours`, never named or shown as third-party conformance.
//! The Robot files in testing/conformance replay captures we recorded; Robot Framework, openai-python and the
//! Agents SDK are only the instruments.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

#[test]
fn the_registered_streams_suite_is_not_named_third_party() {
    let list =
        fs::read_to_string(root().join("testing/conformance/suites.tsv")).expect("suites.tsv");
    for line in list
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
    {
        assert!(
            !line.contains("third-party"),
            "an own check is not third-party conformance: {line}"
        );
    }
    assert!(
        root()
            .join("testing/conformance/own-streams/run.sh")
            .is_file(),
        "the launcher lives in own-streams/"
    );
    let run =
        fs::read_to_string(root().join("testing/conformance/own-streams/run.sh")).expect("run.sh");
    assert!(
        run.contains("Busbar's own check"),
        "the run states its origin"
    );
}
