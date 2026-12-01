// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! The plane has one grant kind, its root term (ARCH-DECISIONS 7): the walk of its socket doors,
//! the mint's grant ask, the refused mint's audit resource and the ticket's resource all name it.

use super::*;
use busbar_plugin_sdk::plane::{self as p, tag as t};
use busbar_plugin_sdk::records::Records;
use busbar_plugin_sdk::typed::plane::Staged;

/// The mint asks core one question, under the root term `describe` states and the member the
/// ticket will be bound to: never under another plane's kind.
#[test]
fn the_mint_asks_under_the_root_term() {
    let mut out = Staged::new();
    assert!(ask_entitle(&mut out, "voice-eu").is_ok());
    let records: Vec<_> = Records::new(out.as_bytes())
        .filter_map(Result::ok)
        .collect();
    assert_eq!(records.len(), 1, "one ask and nothing else");
    assert_eq!(records[0].tag, t::ENTITLE);
    let (head, tail) = records[0].pod_tail::<p::EntitleRec>().expect("the head");
    assert_eq!(head.check, CHECK);
    assert_eq!(tail, format!("{}:voice-eu", settings::ROOT_TERM).as_bytes());
    assert_eq!(tail, b"streams:voice-eu");
}

/// The refused mint's audit resource and the ticket's resource name the same grant the mint
/// asked under.
#[test]
fn the_audit_and_the_ticket_name_the_root_term() {
    assert_eq!(reply::entry_resource("voice-eu"), "streams:voice-eu");
    let mut cfg = StreamsCfg::default();
    cfg.session.model = Some("voice-eu".to_owned());
    let locked = locked_for(Door::Mint, &cfg, cfg.session.clone(), None);
    let mut out = Staged::new();
    let minted = reply::ProviderMint {
        value: "ek_provider_fixture".to_owned(),
        expires_at: 1_800_000_000,
        session: locked.ga_session(),
    };
    let target = reply::MintTarget {
        provider: "rt".to_owned(),
        upstream: "rt-upstream".to_owned(),
        base_path: String::new(),
        path: None,
    };
    assert!(ask_issue(
        &mut out,
        &locked,
        Some("voice-eu"),
        &minted,
        &target,
        1_799_999_400,
        reply::TTL_SECS
    )
    .is_ok());

    let intent = Records::new(out.as_bytes())
        .filter_map(Result::ok)
        .find(|rec| rec.tag == t::I_ISSUE_FOR_RESOURCE)
        .expect("the issue intent");
    let (_, tail) = intent.pod_tail::<p::IssueRec>().expect("the head");
    let resource = Records::new(tail)
        .filter_map(Result::ok)
        .find(|rec| rec.tag == t::IR_RESOURCE)
        .and_then(|rec| rec.text().ok().map(str::to_owned))
        .expect("the resource");
    assert_eq!(resource, reply::entry_resource("voice-eu"));
}

/// The plane's non-codec source spells its grant kind once, as the root term; it names no
/// other plane's kind and writes no wire grant name (forming `allowed_<term>` is core's).
#[test]
fn the_root_term_is_the_one_kind_text_in_source() {
    let sources = [
        ("calls.rs", include_str!("../calls.rs")),
        ("cold.rs", include_str!("../cold.rs")),
        ("config.rs", include_str!("../config.rs")),
        ("counts.rs", include_str!("../counts.rs")),
        ("door.rs", include_str!("../door.rs")),
        ("lib.rs", include_str!("../lib.rs")),
        ("media.rs", include_str!("../media.rs")),
        ("meta.rs", include_str!("../meta.rs")),
        ("plane.rs", include_str!("../plane.rs")),
        ("provider.rs", include_str!("../provider.rs")),
        ("reply.rs", include_str!("../reply.rs")),
        ("route_record.rs", include_str!("../route_record.rs")),
        ("session.rs", include_str!("../session.rs")),
        ("session_pump.rs", include_str!("../session_pump.rs")),
        ("session_unit.rs", include_str!("../session_unit.rs")),
        ("settings.rs", include_str!("../settings.rs")),
        ("spans.rs", include_str!("../spans.rs")),
        ("splice.rs", include_str!("../splice.rs")),
    ];
    let term = format!("\"{}\"", settings::ROOT_TERM);
    let foreign = [
        concat!("\"po", "ol\""),
        concat!("\"po", "ol:"),
        concat!("\"strea", "ming:"),
        concat!("KIND_", "STREAMING"),
    ];
    // A wire grant name starts a word (`disallowed_macros` is a lint, not a grant).
    let grant = concat!("allo", "wed_");
    let mut definitions = 0;
    for (file, text) in sources {
        for (at, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            definitions += code.matches(term.as_str()).count();
            // The one exception: the member-set metric label key core publishes is 1.5.5's
            // word, kept byte-identical (D_METRIC_LABEL, settings::METRIC_WORDS); it is a
            // label name, not a plane kind or grant.
            let label = code.starts_with(concat!("(\"member_set_", "label\", "));
            for bad in foreign {
                assert!(label || !code.contains(bad), "{file}:{}: {bad}", at + 1);
            }
            for (start, _) in code.match_indices(grant) {
                let word_start = code[..start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
                assert!(!word_start, "{file}:{}: {grant}", at + 1);
            }
        }
    }
    assert_eq!(
        definitions, 1,
        "the kind text is defined once: settings::ROOT_TERM"
    );
}
