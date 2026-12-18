// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors

//! THE BRIDGE COVERAGE SUITE (STREAMS-P3-S3-COVERAGE, STREAMS-P3-DESIGN.md s4 slice 3): every caller
//! dialect x member dialect pair the plane serves, replayed through the session unit the plane builds
//! for it, every frame the plane synthesizes held to the vendors' documents by the shared checker.
//!
//! - The pairs are the served rows of the cross-dialect table (`xdialect/cells.tsv`), never a list of
//!   this file's own.
//! - The corpus. The live captures (`testing/voice-capture/transcripts/`) have not landed, so the GA
//!   corpus is SYNTHETIC: the three hand-written fixture transcripts [`SYNTHETIC`] names. Every
//!   capture transcript found under `transcripts/` is replayed too, on every pair whose caller or
//!   member speaks its dialect; a file there that is neither a transcript nor the slot notes fails.
//! - Strict: every OpenAI event a bridge synthesizes (to an OpenAI caller, or to an OpenAI member) is
//!   an instance of its documented schema in `openai-realtime-schemas.json` and carries no member
//!   that schema does not name (`check_strict`; Rust only, no Python in generic CI). Live frames
//!   carry only documented members; frames to the carrier carry exactly the documented ones.
//! - The state invariants of a synthesized OpenAI server stream (one response at a time, exactly
//!   one `response.done` per `response.created`, items and parts opened and closed in pairs,
//!   deltas only inside the open response and item), each Live function call told once, and nothing
//!   after a bridge closes. An interleaving property test drives both bridges with a fixed seed
//!   ([`SEED`]) and case count ([`CASES`]).
//! - The xdialect cases replayed in-process on every served row: the scripts complete, the session
//!   settles the case's bill, and the degraded audit rows equal the case's `dropped[]` entries for
//!   the pair (XD-DEGRADED-CHECK, held here on every plane build).
//! - Endings in the caller's dialect: an OpenAI caller's last word is an `error`, a Live caller's a
//!   `goAway`, the carrier's the close alone.
//! - Recorded Agents SDK client transcripts (`transcripts/agents-sdk/`) replay with zero `error`
//!   events; none is recorded yet, and the slot says so.
//! - The emitted OpenAI frames are the third-party conformance job's input
//!   (`testing/voice-capture/replays/openai/`, see `testing/voice-capture/README.md`): this suite
//!   holds the committed inventory to the bridges' own output, frame for frame. After a deliberate
//!   change, `BUSBAR_BLESS_REPLAYS=1` rewrites it from the bridges.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use busbar_plugin_sdk::records::Records;
use busbar_plugin_sdk::typed::plane::Staged;
use serde_json::value::RawValue;
use serde_json::Value;

use super::check::{GeminiDoc, OpenAi, Side, TwilioDoc};
use crate::codec::ir::config::SessionConfig;
use crate::door::Door;
use crate::plane::Unit;
use crate::provider::{GEMINI_LIVE, OPENAI_REALTIME};
use crate::session_unit::{Carry, CumulativeUnits, CLASSES};

/// The telephony caller dialect (the carrier's door).
const TWILIO: &str = "twilio_media_streams";

/// The synthetic GA corpus, one hand-written transcript per dialect, standing in until the captures
/// land (`testing/voice-capture/README.md`).
const SYNTHETIC: [(&str, &str); 3] = [
    (
        OPENAI_REALTIME,
        "testing/voice-conformance/fixtures/openai/transcript.jsonl",
    ),
    (
        GEMINI_LIVE,
        "testing/voice-conformance/fixtures/gemini/transcript.jsonl",
    ),
    (
        TWILIO,
        "testing/voice-conformance/fixtures/twilio/transcript.jsonl",
    ),
];

/// The interleaving property test's fixed seed and case count.
const SEED: u64 = 0x5333_c0de_2026_1123;
const CASES: usize = 256;
/// Events per property case, after readiness.
const STEPS: u64 = 24;

/// The repository root.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(rel: &str) -> String {
    let path = root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------------------------------------
// The pairs and their session units
// ---------------------------------------------------------------------------------------------

/// A served row of the cross-dialect table: caller dialect, member dialect, case.
#[derive(Clone, Debug)]
struct Row {
    caller: String,
    upstream: String,
    case: String,
}

fn served_rows() -> Vec<Row> {
    let rows: Vec<Row> = read("plane-streams-plugin/tests/vendor_spec/xdialect/cells.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with("caller\t"))
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let c: Vec<&str> = line.split('\t').collect();
            (c.len() == 8 && c[5] == "served").then(|| Row {
                caller: c[0].to_owned(),
                upstream: c[1].to_owned(),
                case: c[4].to_owned(),
            })
        })
        .collect();
    assert_eq!(
        rows.len(),
        6,
        "every caller x member pair is served: {rows:?}"
    );
    rows
}

fn door_of(caller: &str) -> Door {
    match caller {
        OPENAI_REALTIME => Door::Realtime,
        GEMINI_LIVE => Door::Gemini,
        TWILIO => Door::Twilio,
        other => panic!("no door speaks {other}"),
    }
}

fn dialect_of(door: Door) -> &'static str {
    match door {
        Door::Gemini => GEMINI_LIVE,
        Door::Twilio => TWILIO,
        _ => OPENAI_REALTIME,
    }
}

/// The conformance inventory's name for a pair, caller first.
fn short(dialect: &str) -> &'static str {
    match dialect {
        GEMINI_LIVE => "gemini",
        TWILIO => "twilio",
        _ => "openai",
    }
}

/// The operator's lock the replays run under: the member's model and locked instructions, so every
/// pair, relayed or bridged, writes its far end's configuration rather than relaying the caller's.
fn lock_for(upstream: &str) -> SessionConfig {
    SessionConfig {
        model: (upstream == GEMINI_LIVE).then(|| "gemini-live-test".to_owned()),
        instructions: Some("Answer briefly.".to_owned()),
        written: vec!["instructions"],
        ..Default::default()
    }
}

/// Which way a frame went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum To {
    Caller,
    Far,
}

struct Carried {
    to: To,
    /// The ordinal of the input that produced it (0: the session's opening).
    step: u64,
    bytes: Vec<u8>,
}

/// Everything a session unit carried, in emission order, and its degraded audit rows.
#[derive(Default)]
struct Tape {
    frames: Vec<Carried>,
    /// (audit action, text) per degraded row.
    rows: Vec<(String, String)>,
    step: u64,
}

impl Carry for Tape {
    fn degraded(&mut self, dropped: crate::ir::seam::Dropped) {
        let mut out = Staged::new();
        dropped.audit(&mut out).expect("an audit row fits");
        for rec in Records::new(out.as_bytes()).filter_map(Result::ok) {
            let body = rec.body;
            let len = u32::from_le_bytes(body[4..8].try_into().expect("four bytes"));
            let end = 8 + usize::try_from(len).expect("a small action");
            self.rows.push((
                String::from_utf8_lossy(&body[8..end]).into_owned(),
                String::from_utf8_lossy(&body[end..]).into_owned(),
            ));
        }
    }
    fn far_end(&mut self, frame: &[u8]) {
        self.frames.push(Carried {
            to: To::Far,
            step: self.step,
            bytes: frame.to_vec(),
        });
    }
    fn caller(&mut self, frame: &[u8]) {
        self.frames.push(Carried {
            to: To::Caller,
            step: self.step,
            bytes: frame.to_vec(),
        });
    }
}

/// One session as the plane runs it: the unit `upstream` chooses for `door`, opened as the plane
/// opens it (the bridge's opening, then the owed lock on the socket doors), every input recorded.
struct Rig {
    caller_dialect: &'static str,
    far_dialect: &'static str,
    unit: Unit,
    tape: Tape,
    /// Every input frame, so a verbatim relay is told from a synthesized frame.
    fed: BTreeSet<Vec<u8>>,
    /// The frame count when the unit first reported itself closed.
    closed_at: Option<usize>,
    ended: bool,
}

impl Rig {
    fn new(door: Door, upstream: &str) -> Self {
        let far = crate::dialect::far_door(door, upstream);
        let mut lock = lock_for(upstream);
        if far != door {
            assert!(
                crate::dialect::project_lock(&mut lock, door, far).is_ok(),
                "the replay lock projects onto {upstream}"
            );
        }
        let mut unit = Unit::for_provider(door, far, lock, Default::default());
        let mut tape = Tape::default();
        if let Unit::Translated(bridge) = &mut unit {
            bridge.opened(&mut tape);
        }
        if matches!(door, Door::Realtime | Door::Gemini) {
            match &mut unit {
                Unit::Translated(b) => b.owe_lock(),
                Unit::Realtime(u) => u.owe_lock(),
                Unit::Gemini(u) => u.owe_lock(),
            }
        }
        Self {
            caller_dialect: dialect_of(door),
            far_dialect: far.provider().expect("a socket door names its provider"),
            unit,
            tape,
            fed: BTreeSet::new(),
            closed_at: None,
            ended: false,
        }
    }

    fn bridged(&self) -> bool {
        matches!(self.unit, Unit::Translated(_))
    }

    fn closed(&self) -> bool {
        match &self.unit {
            Unit::Translated(b) => b.closed(),
            Unit::Realtime(u) => u.closed(),
            Unit::Gemini(u) => u.closed(),
        }
    }

    fn mark(&mut self) {
        if self.closed_at.is_none() && self.closed() {
            self.closed_at = Some(self.tape.frames.len());
        }
    }

    fn caller(&mut self, frame: &[u8]) {
        self.tape.step += 1;
        self.fed.insert(frame.to_vec());
        let tape = &mut self.tape;
        let ended = match &mut self.unit {
            Unit::Translated(b) => b.caller_piece_into(frame, tape),
            Unit::Realtime(u) => u.caller_piece_into(frame, tape),
            Unit::Gemini(u) => u.caller_piece_into(frame, tape),
        };
        self.ended |= ended;
        self.mark();
    }

    fn far(&mut self, frame: &[u8]) {
        self.tape.step += 1;
        self.fed.insert(frame.to_vec());
        let tape = &mut self.tape;
        match &mut self.unit {
            Unit::Translated(b) => {
                b.far_end_piece_into(frame, tape);
            }
            Unit::Realtime(u) => {
                u.far_end_piece_into(frame, tape);
            }
            Unit::Gemini(u) => {
                u.far_end_piece_into(frame, tape);
            }
        }
        self.mark();
    }

    /// The configure timer fires: a bridge still owed its far end's configuration sends it.
    fn timer(&mut self) -> bool {
        if let Unit::Translated(b) = &mut self.unit {
            if b.needs_configure() {
                self.tape.step += 1;
                b.configure(&mut self.tape);
                return true;
            }
        }
        false
    }

    /// The wall-clock ceiling: the caller is told in its dialect and the session ends.
    fn ceiling(&mut self) {
        self.tape.step += 1;
        let tape = &mut self.tape;
        match &mut self.unit {
            Unit::Translated(b) => b.close_at_ceiling_into(60, tape),
            Unit::Realtime(u) => u.close_at_ceiling_into(60, tape),
            Unit::Gemini(u) => u.close_at_ceiling_into(60, tape),
        }
        self.mark();
    }

    /// The member's socket ends (a bridge renders it to the caller; a relay's driver closes).
    fn far_gone(&mut self) {
        self.tape.step += 1;
        if let Unit::Translated(b) = &mut self.unit {
            b.far_closed(&mut self.tape);
        }
        self.end();
    }

    /// The session ends (the caller left): its open turn settles once.
    fn end(&mut self) {
        match &mut self.unit {
            Unit::Translated(b) => b.end_session(),
            Unit::Realtime(u) => u.end_session(),
            Unit::Gemini(u) => u.end_session(),
        }
        self.mark();
    }

    fn units(&self) -> CumulativeUnits {
        match &self.unit {
            Unit::Translated(b) => b.units(),
            Unit::Realtime(u) => u.units(),
            Unit::Gemini(u) => u.units(),
        }
    }

    /// Whether a frame matching `pointer` = `want` went `to`, at or after `from` among that
    /// direction's frames; `from` moves past it.
    fn seen(&self, to: To, from: &mut usize, pointer: &str, want: &Value) -> bool {
        let frames: Vec<&[u8]> = self
            .tape
            .frames
            .iter()
            .filter(|f| f.to == to)
            .map(|f| f.bytes.as_slice())
            .collect();
        for (i, bytes) in frames.iter().enumerate().skip(*from) {
            let hit = serde_json::from_slice::<Value>(bytes)
                .ok()
                .is_some_and(|v| v.pointer(pointer) == Some(want));
            if hit {
                *from = i + 1;
                return true;
            }
        }
        false
    }

    /// The frames the plane wrote rather than relayed verbatim, parsed, with their direction.
    fn synthesized(&self) -> Vec<(usize, To, Result<Value, String>)> {
        self.tape
            .frames
            .iter()
            .enumerate()
            .filter(|(_, f)| !self.fed.contains(&f.bytes))
            .map(|(n, f)| {
                let parsed = serde_json::from_slice::<Value>(&f.bytes)
                    .map_err(|e| format!("not JSON ({e}): {}", String::from_utf8_lossy(&f.bytes)));
                (n, f.to, parsed)
            })
            .collect()
    }

    /// Every synthesized frame against its document; the stream invariants of a bridge's caller
    /// side; nothing after a bridge closed.
    fn faults(&self, docs: &Docs) -> Vec<String> {
        let bridged = self.caller_dialect != self.far_dialect;
        let mut faults = Vec::new();
        for (n, to, parsed) in self.synthesized() {
            let event = match parsed {
                Ok(v) => v,
                Err(why) => {
                    faults.push(format!("frame {n}: {why}"));
                    continue;
                }
            };
            let (dialect, side) = match to {
                To::Caller => (self.caller_dialect, Side::Server),
                To::Far => (self.far_dialect, Side::Client),
            };
            let verdict = match dialect {
                OPENAI_REALTIME if bridged => docs.openai.check_strict(side, &event).map(|_| ()),
                OPENAI_REALTIME => docs.openai.check(side, &event).map(|_| ()),
                GEMINI_LIVE => docs.gemini.check(side, &event),
                _ => docs.twilio.check(false, &event, true),
            };
            if let Err(why) = verdict {
                faults.push(format!("frame {n} to {to:?} ({dialect}): {why}\n  {event}"));
            }
        }
        if self.bridged() {
            if let Some(at) = self.closed_at {
                for (n, f) in self.tape.frames.iter().enumerate().skip(at) {
                    faults.push(format!(
                        "frame {n} to {:?} after the bridge closed: {}",
                        f.to,
                        String::from_utf8_lossy(&f.bytes)
                    ));
                }
            }
        }
        faults
    }

    /// The caller-side frames, parsed (the unparseable ones are the document check's fault).
    fn to_caller(&self) -> Vec<Value> {
        self.tape
            .frames
            .iter()
            .filter(|f| f.to == To::Caller)
            .filter_map(|f| serde_json::from_slice(&f.bytes).ok())
            .collect()
    }

    /// The invariants of the stream a bridge synthesizes for its caller; `finished` when the session
    /// was ended by a rendering that settles the open response (the ceiling).
    fn stream_faults(&self, finished: bool) -> Vec<String> {
        if !self.bridged() {
            return Vec::new();
        }
        let frames = self.to_caller();
        match self.caller_dialect {
            OPENAI_REALTIME => {
                let mut r = Responses::default();
                for (n, e) in frames.iter().enumerate() {
                    r.see(n, e);
                }
                if finished {
                    r.finish();
                }
                r.faults
            }
            _ => live_stream_faults(&frames),
        }
    }

    /// The frames to an OpenAI side, as conformance transcript lines (synthesized frames only).
    fn openai_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for f in &self.tape.frames {
            let dir = match f.to {
                To::Caller if self.caller_dialect == OPENAI_REALTIME => "server",
                To::Far if self.far_dialect == OPENAI_REALTIME => "client",
                _ => continue,
            };
            if self.fed.contains(&f.bytes) {
                continue;
            }
            let text = std::str::from_utf8(&f.bytes).expect("an OpenAI event is UTF-8");
            assert!(!text.contains('\n'), "one event per line: {text}");
            lines.push(format!(
                "{{\"dir\":\"{dir}\",\"t_ms\":{},\"event\":{text}}}",
                f.step
            ));
        }
        lines
    }
}

/// The three documents' judges.
struct Docs {
    openai: OpenAi,
    gemini: GeminiDoc,
    twilio: TwilioDoc,
}

impl Docs {
    fn new() -> Self {
        Self {
            openai: OpenAi::new(),
            gemini: GeminiDoc::pinned(),
            twilio: TwilioDoc::pinned(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The invariants
// ---------------------------------------------------------------------------------------------

/// The response state of a synthesized OpenAI server stream (STREAMS-P3-DESIGN.md s2.5).
#[derive(Default)]
struct Responses {
    active: Option<String>,
    created: BTreeSet<String>,
    done: BTreeSet<String>,
    /// Open output items, by item id, with their response.
    items: BTreeMap<String, String>,
    /// Open content parts: (item id, content index).
    parts: BTreeSet<(String, u64)>,
    faults: Vec<String>,
}

impl Responses {
    fn fault(&mut self, n: usize, why: String) {
        self.faults.push(format!("caller frame {n}: {why}"));
    }

    fn see(&mut self, n: usize, e: &Value) {
        let kind = e["type"].as_str().unwrap_or_default();
        let response = e["response_id"].as_str().map(str::to_owned);
        let item = e["item_id"].as_str().unwrap_or_default().to_owned();
        match kind {
            "response.created" => {
                let id = e["response"]["id"].as_str().unwrap_or_default().to_owned();
                if let Some(open) = self.active.clone() {
                    self.fault(n, format!("response {id} created while {open} is active"));
                }
                if !self.created.insert(id.clone()) {
                    self.fault(n, format!("response {id} created twice"));
                }
                self.active = Some(id);
            }
            "response.done" => {
                let id = e["response"]["id"].as_str().unwrap_or_default().to_owned();
                if !self.created.contains(&id) {
                    self.fault(n, format!("response.done for {id}, never created"));
                }
                if !self.done.insert(id.clone()) {
                    self.fault(n, format!("response {id} done twice"));
                }
                if self.active.as_deref() != Some(id.as_str()) {
                    let active = self.active.clone();
                    self.fault(
                        n,
                        format!("response.done for {id}; the active one is {active:?}"),
                    );
                }
                let open: Vec<String> = self
                    .items
                    .iter()
                    .filter(|(_, r)| **r == id)
                    .map(|(i, _)| i.clone())
                    .collect();
                if !open.is_empty() {
                    self.fault(n, format!("response {id} done with items open {open:?}"));
                }
                self.active = None;
            }
            "response.output_item.added" => {
                let id = e["item"]["id"].as_str().unwrap_or_default().to_owned();
                if response != self.active {
                    let active = self.active.clone();
                    self.fault(
                        n,
                        format!("item {id} added to {response:?}; active {active:?}"),
                    );
                }
                if self
                    .items
                    .insert(id.clone(), response.unwrap_or_default())
                    .is_some()
                {
                    self.fault(n, format!("item {id} added twice"));
                }
            }
            "response.output_item.done" => {
                let id = e["item"]["id"].as_str().unwrap_or_default().to_owned();
                if self.items.remove(&id).is_none() {
                    self.fault(n, format!("item {id} done, never added"));
                }
                if self.parts.iter().any(|(i, _)| *i == id) {
                    self.fault(n, format!("item {id} done with content parts open"));
                }
            }
            "response.content_part.added" => {
                let index = e["content_index"].as_u64().unwrap_or_default();
                if !self.items.contains_key(&item) {
                    self.fault(n, format!("part {index} added to item {item}, not open"));
                }
                if !self.parts.insert((item.clone(), index)) {
                    self.fault(n, format!("part {index} of item {item} added twice"));
                }
            }
            "response.content_part.done" => {
                let index = e["content_index"].as_u64().unwrap_or_default();
                if !self.parts.remove(&(item.clone(), index)) {
                    self.fault(n, format!("part {index} of item {item} done, never added"));
                }
            }
            k if k.starts_with("response.") && (k.ends_with(".delta") || k.ends_with(".done")) => {
                if response != self.active {
                    let active = self.active.clone();
                    self.fault(n, format!("{k} for {response:?}; active {active:?}"));
                }
                if !item.is_empty() && !self.items.contains_key(&item) {
                    self.fault(n, format!("{k} for item {item}, not open"));
                }
                if k != "response.function_call_arguments.delta"
                    && k != "response.function_call_arguments.done"
                {
                    match e["content_index"].as_u64() {
                        Some(index) if self.parts.contains(&(item.clone(), index)) => {}
                        Some(index) => {
                            self.fault(n, format!("{k} for part {index} of item {item}, not open"));
                        }
                        None => {
                            self.fault(n, format!("{k} missing content_index for item {item}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The session's end settled every response it opened.
    fn finish(&mut self) {
        if let Some(id) = self.active.clone() {
            self.faults
                .push(format!("response {id} still active at the end"));
        }
        let unfinished: Vec<String> = self.created.difference(&self.done).cloned().collect();
        if !unfinished.is_empty() {
            self.faults
                .push(format!("responses never done: {unfinished:?}"));
        }
    }
}

/// A Live caller is told each function call once.
fn live_stream_faults(frames: &[Value]) -> Vec<String> {
    let mut told = BTreeSet::new();
    let mut faults = Vec::new();
    for (n, e) in frames.iter().enumerate() {
        let calls = e
            .pointer("/toolCall/functionCalls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for call in calls {
            let id = call["id"].as_str().unwrap_or_default().to_owned();
            if !told.insert(id.clone()) {
                faults.push(format!("caller frame {n}: function call {id} told twice"));
            }
        }
    }
    faults
}

// ---------------------------------------------------------------------------------------------
// Transcripts
// ---------------------------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct Line {
    dir: String,
    t_ms: u64,
    #[serde(default)]
    event: Option<Box<RawValue>>,
}

/// A transcript's frames: (t_ms, client?, exact bytes).
struct Transcript {
    name: String,
    dialect: &'static str,
    frames: Vec<(u64, bool, Vec<u8>)>,
}

fn transcript(name: &str, text: &str, dialect: Option<&'static str>) -> Transcript {
    let mut frames = Vec::new();
    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let line: Line =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{name}:{}: {e}", n + 1));
        if let Some(event) = line.event {
            if line.dir == "client" || line.dir == "server" {
                frames.push((
                    line.t_ms,
                    line.dir == "client",
                    event.get().as_bytes().to_vec(),
                ));
            }
        }
    }
    // A capture's dialect is its client's: an OpenAI client event names a `type`, a carrier frame
    // an `event`, a Live message neither.
    let dialect = dialect.unwrap_or_else(|| {
        let first = frames
            .iter()
            .find(|f| f.1)
            .and_then(|f| serde_json::from_slice::<Value>(&f.2).ok())
            .unwrap_or_else(|| panic!("{name}: no client frame"));
        if first.get("type").is_some() {
            OPENAI_REALTIME
        } else if first.get("event").is_some() {
            TWILIO
        } else {
            GEMINI_LIVE
        }
    });
    Transcript {
        name: name.to_owned(),
        dialect,
        frames,
    }
}

fn synthetic() -> Vec<Transcript> {
    SYNTHETIC
        .iter()
        .map(|(dialect, rel)| transcript(rel, &read(rel), Some(*dialect)))
        .collect()
}

/// Every file under `dir`, recursively, relative to the repository root.
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// The capture transcripts: every `*.jsonl` under `testing/voice-capture/transcripts/`, Agents SDK
/// recordings (`agents-sdk/`) apart. Any other file there but the slot notes fails.
fn captures() -> (Vec<Transcript>, Vec<Transcript>) {
    let base = root().join("testing/voice-capture/transcripts");
    let mut files = Vec::new();
    files_under(&base, &mut files);
    files.sort();
    let (mut corpus, mut agents) = (Vec::new(), Vec::new());
    for path in files {
        let rel = path
            .strip_prefix(&base)
            .expect("under the transcripts")
            .to_string_lossy()
            .into_owned();
        if path.file_name().is_some_and(|n| n == "SLOT.md") {
            continue;
        }
        assert!(
            rel.ends_with(".jsonl"),
            "{rel}: only transcripts and slot notes belong under transcripts/"
        );
        let text = std::fs::read_to_string(&path).expect("a capture reads");
        if rel.starts_with("agents-sdk/") {
            agents.push(transcript(&rel, &text, Some(OPENAI_REALTIME)));
        } else {
            corpus.push(transcript(&rel, &text, None));
        }
    }
    (corpus, agents)
}

/// One session replayed on `row` from the caller frames of `caller` and the member frames of
/// `far`, in time order (the caller first at a tie), ended at the ceiling.
fn replay(row: &Row, caller: &Transcript, far: &Transcript) -> Rig {
    let door = door_of(&row.caller);
    let mut rig = Rig::new(door, &row.upstream);
    let mut feed: Vec<(u64, u8, bool, &[u8])> = caller
        .frames
        .iter()
        .filter(|f| f.1)
        .map(|f| (f.0, 0, true, f.2.as_slice()))
        .chain(
            far.frames
                .iter()
                .filter(|f| !f.1)
                .map(|f| (f.0, 1, false, f.2.as_slice())),
        )
        .collect();
    feed.sort_by_key(|f| (f.0, f.1));
    for (_, _, from_caller, bytes) in feed {
        if rig.ended || rig.closed() {
            break;
        }
        if from_caller {
            rig.caller(bytes);
        } else {
            rig.far(bytes);
        }
    }
    rig
}

/// The transcripts that drive a pair's caller and member sides: the synthetic corpus, and each
/// capture in place of the corpus transcript of its dialect.
fn sources<'t>(
    row: &Row,
    corpus: &'t [Transcript],
    caps: &'t [Transcript],
) -> Vec<(&'t Transcript, &'t Transcript)> {
    let pick = |dialect: &str| {
        corpus
            .iter()
            .find(|t| t.dialect == dialect)
            .expect("the corpus has every dialect")
    };
    let (caller, far) = (pick(row.caller.as_str()), pick(row.upstream.as_str()));
    let mut out = vec![(caller, far)];
    for cap in caps {
        if cap.dialect == row.caller {
            out.push((cap, far));
        }
        if cap.dialect == row.upstream {
            out.push((caller, cap));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// The replay suite
// ---------------------------------------------------------------------------------------------

/// The corpus says what it is: the synthetic transcripts are named, each exists and is replayed,
/// and every capture under `transcripts/` is replayed on the pairs of its dialect.
#[test]
fn the_corpus_names_its_synthetic_transcripts_and_replays_every_capture() {
    let corpus = synthetic();
    let (caps, agents) = captures();
    for t in &corpus {
        assert!(
            t.frames.iter().any(|f| f.1) && t.frames.iter().any(|f| !f.1),
            "{}: a synthetic transcript has both sides",
            t.name
        );
    }
    let rows = served_rows();
    let mut replayed: BTreeSet<&str> = BTreeSet::new();
    for row in &rows {
        for (caller, far) in sources(row, &corpus, &caps) {
            replayed.insert(caller.name.as_str());
            replayed.insert(far.name.as_str());
        }
    }
    for t in corpus.iter().chain(&caps) {
        assert!(
            replayed.contains(t.name.as_str()),
            "{} is not replayed",
            t.name
        );
    }
    // Visible, never skipped: what the corpus is made of.
    println!(
        "bridge corpus: {} synthetic ({}), {} captured, {} Agents SDK recording(s)",
        corpus.len(),
        SYNTHETIC.map(|(_, rel)| rel).join(", "),
        caps.len(),
        agents.len()
    );
}

/// Every served pair replays the corpus (and every capture): each frame the plane synthesizes is
/// documented (strictly, for OpenAI events a bridge writes), a bridge's caller stream keeps its
/// invariants and says nothing after it closed, and the ceiling ends the session in the caller's
/// own dialect.
#[test]
fn every_pair_replays_the_corpus_within_the_documents_and_the_invariants() {
    let docs = Docs::new();
    let corpus = synthetic();
    let (caps, _) = captures();
    let mut faults = Vec::new();
    for row in served_rows() {
        for (caller, far) in sources(&row, &corpus, &caps) {
            let mut rig = replay(&row, caller, far);
            let before = rig.tape.frames.len();
            rig.ceiling();
            let last: Vec<Value> = rig.tape.frames[before..]
                .iter()
                .filter(|f| f.to == To::Caller)
                .filter_map(|f| serde_json::from_slice(&f.bytes).ok())
                .collect();
            let ending_ok = match rig.caller_dialect {
                OPENAI_REALTIME => last.last().is_some_and(|e| e["type"] == "error"),
                GEMINI_LIVE => last.last().is_some_and(|e| e.get("goAway").is_some()),
                _ => last.is_empty(),
            };
            let label = format!(
                "{}->{} [{} x {}]",
                row.caller, row.upstream, caller.name, far.name
            );
            if !rig.ended && !ending_ok {
                faults.push(format!(
                    "{label}: the ceiling is not rendered in the caller's dialect: {last:?}"
                ));
            }
            // Nothing after the close: the member keeps talking, the bridge says nothing more.
            if let Some(frame) = far.frames.iter().find(|f| !f.1) {
                rig.far(&frame.2);
            }
            let finished = !rig.ended;
            for f in rig
                .faults(&docs)
                .into_iter()
                .chain(rig.stream_faults(finished))
            {
                faults.push(format!("{label}: {f}"));
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

// ---------------------------------------------------------------------------------------------
// The xdialect cases, in-process (XD-DEGRADED-CHECK)
// ---------------------------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct CaseScripts {
    caller: BTreeMap<String, Party>,
    upstream: BTreeMap<String, Party>,
}
#[derive(serde::Deserialize)]
struct Party {
    whole: Whole,
}
#[derive(serde::Deserialize)]
struct Whole {
    session: Vec<Step>,
}
#[derive(serde::Deserialize)]
struct Step {
    #[serde(default)]
    send: Option<Box<RawValue>>,
    #[serde(default, rename = "await")]
    wait: Option<Wait>,
}
#[derive(serde::Deserialize)]
struct Wait {
    pointer: String,
    value: Value,
}

/// A case's scripts run against each other through the pair's unit until neither can move (the
/// configure timer fires once when both wait): `Err` names where a script stalled.
fn run_case(row: &Row, scripts: &CaseScripts) -> (Rig, Result<(), String>) {
    let caller = &scripts.caller[&row.caller].whole.session;
    let far = &scripts.upstream[&row.upstream].whole.session;
    let mut rig = Rig::new(door_of(&row.caller), &row.upstream);
    let (mut ci, mut ui, mut cseen, mut useen) = (0, 0, 0, 0);
    let mut timer = true;
    loop {
        let mut moved = false;
        while ci < caller.len() && !rig.ended {
            let step = &caller[ci];
            if let Some(send) = &step.send {
                rig.caller(send.get().as_bytes());
            } else if let Some(w) = &step.wait {
                if !rig.seen(To::Caller, &mut cseen, &w.pointer, &w.value) {
                    break;
                }
            }
            ci += 1;
            moved = true;
        }
        while ui < far.len() && !rig.ended {
            let step = &far[ui];
            if let Some(send) = &step.send {
                rig.far(send.get().as_bytes());
            } else if let Some(w) = &step.wait {
                if !rig.seen(To::Far, &mut useen, &w.pointer, &w.value) {
                    break;
                }
            }
            ui += 1;
            moved = true;
        }
        if !moved {
            if timer && rig.timer() {
                timer = false;
                continue;
            }
            break;
        }
    }
    let done = if ci == caller.len() && ui == far.len() {
        Ok(())
    } else {
        Err(format!(
            "stalled at caller step {ci} of {} and upstream step {ui} of {}",
            caller.len(),
            far.len()
        ))
    };
    (rig, done)
}

fn case_doc(case: &str) -> (String, Value) {
    let text = read(&format!(
        "plane-streams-plugin/tests/vendor_spec/xdialect/cases/{case}.json"
    ));
    let doc: Value = serde_json::from_str(&text).expect("a case is JSON");
    (text, doc)
}

/// Every served row runs its xdialect case in-process: both scripts complete, every synthesized
/// frame is documented, the degraded audit rows are exactly the case's `dropped[]` entries for the
/// pair (one row per entry, by audit action), and the ended session settles the case's bill.
#[test]
fn every_served_row_runs_its_case_with_exactly_its_declared_drops_and_its_bill() {
    let docs = Docs::new();
    let mut faults = Vec::new();
    for row in served_rows() {
        let label = format!("{}->{} ({})", row.caller, row.upstream, row.case);
        let (text, doc) = case_doc(&row.case);
        let scripts: CaseScripts = serde_json::from_str(&text).expect("the case scripts read");
        let (mut rig, done) = run_case(&row, &scripts);
        if let Err(why) = done {
            faults.push(format!("{label}: {why}"));
        }
        let mut declared: Vec<String> = doc["dropped"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| {
                d["caller"] == row.caller.as_str() && d["upstream"] == row.upstream.as_str()
            })
            .map(|d| d["audit"].as_str().unwrap_or_default().to_owned())
            .collect();
        let mut emitted: Vec<String> = rig.tape.rows.iter().map(|(a, _)| a.clone()).collect();
        declared.sort();
        emitted.sort();
        if declared != emitted {
            faults.push(format!(
                "{label}: the case declares {declared:?} degraded rows, the session wrote {:?}",
                rig.tape.rows
            ));
        }
        for f in rig
            .faults(&docs)
            .into_iter()
            .chain(rig.stream_faults(false))
        {
            faults.push(format!("{label}: {f}"));
        }
        rig.far_gone();
        let units = rig.units();
        for (class, name) in CLASSES.iter().enumerate() {
            let want = doc["units"][*name].as_u64().unwrap_or_default();
            if units.totals[class] != want {
                faults.push(format!(
                    "{label}: {name} settled {} where the case bills {want}",
                    units.totals[class]
                ));
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// A relayed row (the caller speaks its member's dialect) hands the far end each request fact of
/// its case at the member's pointer: the far end's `n`th frame holds what `/frames/{n}/...`
/// names, as the engine's xdialect check 4 reads it (`gemini_live->gemini_live`: "tool_result was
/// not carried: gemini_live has nothing at /frames/2/toolResponse").
#[test]
fn every_relayed_row_hands_its_member_each_request_fact_of_its_case() {
    let mut faults = Vec::new();
    for row in served_rows()
        .into_iter()
        .filter(|row| row.caller == row.upstream)
    {
        let label = format!("{}->{} ({})", row.caller, row.upstream, row.case);
        let (text, doc) = case_doc(&row.case);
        let scripts: CaseScripts = serde_json::from_str(&text).expect("the case scripts read");
        let (rig, done) = run_case(&row, &scripts);
        if let Err(why) = done {
            faults.push(format!("{label}: {why}"));
        }
        let far: Vec<Value> = rig
            .tape
            .frames
            .iter()
            .filter(|f| f.to == To::Far)
            .map(|f| serde_json::from_slice(&f.bytes).unwrap_or(Value::Null))
            .collect();
        let envelope = serde_json::json!({ "frames": far.clone() });
        for fact in doc["facts"].as_array().into_iter().flatten() {
            if fact["on"] != "request" {
                continue;
            }
            let Some(at) = fact["at"][row.upstream.as_str()].as_str() else {
                continue;
            };
            if !at.starts_with("/frames/") {
                continue;
            }
            if envelope.pointer(at).is_none() {
                faults.push(format!(
                    "{label}: fact `{}` was not carried: the far end has nothing at {at} (it read {far:?})",
                    fact["id"].as_str().unwrap_or_default()
                ));
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

// ---------------------------------------------------------------------------------------------
// Agents SDK
// ---------------------------------------------------------------------------------------------

/// A Live member that answers: `setupComplete` to the setup, and a short model turn to each turn the
/// caller completes, left speaking until the caller's next turn completes it (as a member still
/// talking when the caller barges in or cancels).
fn live_member_answers(frame: &Value, speaking: &mut bool) -> Vec<&'static [u8]> {
    if frame.get("setup").is_some() {
        return vec![br#"{"setupComplete":{}}"#.as_slice()];
    }
    let turn = frame.pointer("/clientContent/turnComplete") == Some(&Value::Bool(true))
        || frame.pointer("/realtimeInput/activityEnd").is_some();
    let mut answer = Vec::new();
    if turn {
        if *speaking {
            answer.push(br#"{"serverContent":{"turnComplete":true}}"#.as_slice());
        }
        answer.push(br#"{"serverContent":{"modelTurn":{"parts":[{"text":"ok"}]}}}"#.as_slice());
        *speaking = true;
    }
    answer
}

/// The `error` events a session sent its OpenAI caller.
fn errors(rig: &Rig) -> Vec<Value> {
    rig.to_caller()
        .into_iter()
        .filter(|e| e["type"] == "error")
        .collect()
}

/// A recorded client frame as the SDK would send it to this session: a `conversation.item.truncate`
/// or `conversation.item.retrieve` names the item the SDK is playing, which is the last assistant
/// item this session rendered to it, not the id the recording's server gave. Every other frame, and
/// one sent before any assistant item, is the recording's own.
fn playing_item(rig: &Rig, bytes: &[u8]) -> Vec<u8> {
    let Ok(mut event) = serde_json::from_slice::<Value>(bytes) else {
        return bytes.to_vec();
    };
    if !matches!(
        event["type"].as_str(),
        Some("conversation.item.truncate" | "conversation.item.retrieve")
    ) {
        return bytes.to_vec();
    }
    let Some(playing) = rig
        .to_caller()
        .into_iter()
        .rev()
        .find(|e| e["type"] == "response.output_item.added" && e["item"]["role"] == "assistant")
        .and_then(|e| e["item"]["id"].as_str().map(String::from))
    else {
        return bytes.to_vec();
    };
    event["item_id"] = Value::String(playing);
    serde_json::to_vec(&event).expect("a JSON value serializes")
}

/// Recorded Agents SDK client transcripts replay with zero `error` events: on an OpenAI member
/// (its recorded server frames) and bridged to a Live member that answers each turn. The recorded
/// capture (`transcripts/agents-sdk/transcript.jsonl`) and the GA corpus's client side, the same
/// tools and interruption scenario, are held to the same rule.
#[test]
fn agents_sdk_transcripts_replay_with_zero_error_events() {
    let (_, agents) = captures();
    assert!(
        root()
            .join("testing/voice-capture/transcripts/agents-sdk/SLOT.md")
            .is_file(),
        "the Agents SDK slot is kept"
    );
    let corpus = synthetic();
    let stand_in = corpus
        .iter()
        .find(|t| t.dialect == OPENAI_REALTIME)
        .expect("the corpus has an OpenAI transcript");
    let mut faults = Vec::new();
    for t in agents.iter().chain([stand_in]) {
        // On an OpenAI member: the recording's own server frames.
        let native = Row {
            caller: OPENAI_REALTIME.to_owned(),
            upstream: OPENAI_REALTIME.to_owned(),
            case: String::new(),
        };
        let rig = replay(&native, t, t);
        for e in errors(&rig) {
            faults.push(format!("{} on openai_realtime: {e}", t.name));
        }
        // Bridged to a Live member that answers each turn.
        let mut rig = Rig::new(Door::Realtime, GEMINI_LIVE);
        let mut told = 0;
        let mut speaking = false;
        for (_, client, bytes) in &t.frames {
            if rig.ended || rig.closed() {
                continue;
            }
            if !client {
                if speaking
                    && serde_json::from_slice::<Value>(bytes)
                        .ok()
                        .and_then(|v| v["type"].as_str().map(|ty| ty == "response.done"))
                        .unwrap_or(false)
                {
                    rig.far(br#"{"serverContent":{"turnComplete":true}}"#);
                    speaking = false;
                }
                continue;
            }
            rig.caller(&playing_item(&rig, bytes));
            loop {
                let far: Vec<Value> = rig
                    .tape
                    .frames
                    .iter()
                    .filter(|f| f.to == To::Far)
                    .skip(told)
                    .filter_map(|f| serde_json::from_slice(&f.bytes).ok())
                    .collect();
                if far.is_empty() {
                    break;
                }
                told += far.len();
                for frame in &far {
                    for answer in live_member_answers(frame, &mut speaking) {
                        rig.far(answer);
                    }
                }
            }
        }
        for e in errors(&rig) {
            faults.push(format!("{} on gemini_live: {e}", t.name));
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

// ---------------------------------------------------------------------------------------------
// The interleaving property test
// ---------------------------------------------------------------------------------------------

/// xorshift64*: the property test's fixed, dependency-free sequence.
struct Rng(u64);

impl Rng {
    fn draw(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.draw() % n
    }
}

/// One random event for an OpenAI caller on a Live member: the member's interrupted-before-or-after
/// turnComplete, tool calls during barge-in, goAway mid-response, and the caller's own input.
fn openai_on_live_event(rng: &mut Rng, calls: &mut u64) -> (bool, String) {
    let call = |n: u64| format!("fc{n}");
    match rng.below(16) {
        0 => (false, r#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAAAAAA"}}]}}}"#.to_owned()),
        1 => (false, r#"{"serverContent":{"modelTurn":{"parts":[{"text":"hi"}]}}}"#.to_owned()),
        2 => (false, r#"{"serverContent":{"outputTranscription":{"text":"hi"}}}"#.to_owned()),
        3 => {
            *calls += 1;
            (false, format!(r#"{{"toolCall":{{"functionCalls":[{{"id":"{}","name":"get_weather","args":{{"city":"Paris"}}}}]}}}}"#, call(*calls)))
        }
        4 => (false, r#"{"serverContent":{"interrupted":true}}"#.to_owned()),
        5 => (false, r#"{"serverContent":{"turnComplete":true}}"#.to_owned()),
        6 => (false, r#"{"usageMetadata":{"promptTokenCount":10,"responseTokenCount":5,"totalTokenCount":15}}"#.to_owned()),
        7 => (false, r#"{"goAway":{"timeLeft":"10s"}}"#.to_owned()),
        8 => (false, r#"{"serverContent":{"inputTranscription":{"text":"hello"}}}"#.to_owned()),
        9 => (false, format!(r#"{{"toolCallCancellation":{{"ids":["{}"]}}}}"#, call(*calls))),
        10 => (true, r#"{"type":"input_audio_buffer.append","audio":"AAAAAAAA"}"#.to_owned()),
        11 => (true, r#"{"type":"response.create"}"#.to_owned()),
        12 => (true, r#"{"type":"response.cancel"}"#.to_owned()),
        13 => (true, format!(r#"{{"type":"conversation.item.create","item":{{"type":"function_call_output","call_id":"{}","output":"{{}}"}}}}"#, call(*calls))),
        14 => (true, r#"{"type":"input_audio_buffer.commit"}"#.to_owned()),
        _ => (true, r#"{"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#.to_owned()),
    }
}

/// One random event for a Live caller on an OpenAI member.
fn live_on_openai_event(rng: &mut Rng, resp: &mut u64, calls: &mut u64) -> (bool, String) {
    let r = *resp;
    match rng.below(14) {
        0 => {
            *resp += 1;
            (false, format!(r#"{{"type":"response.created","event_id":"e","response":{{"id":"resp_{}","object":"realtime.response","status":"in_progress","output":[]}}}}"#, *resp))
        }
        1 => (false, format!(r#"{{"type":"response.output_item.added","event_id":"e","response_id":"resp_{r}","output_index":0,"item":{{"id":"item_{r}","object":"realtime.item","type":"message","role":"assistant","status":"in_progress","content":[]}}}}"#)),
        2 => (false, format!(r#"{{"type":"response.output_audio.delta","event_id":"e","response_id":"resp_{r}","item_id":"item_{r}","output_index":0,"content_index":0,"delta":"AAAAAAAA"}}"#)),
        3 => (false, format!(r#"{{"type":"response.output_audio_transcript.delta","event_id":"e","response_id":"resp_{r}","item_id":"item_{r}","output_index":0,"content_index":0,"delta":"hi"}}"#)),
        4 => {
            *calls += 1;
            let k = *calls;
            (false, format!(r#"{{"type":"response.function_call_arguments.done","event_id":"e","response_id":"resp_{r}","item_id":"fc_item_{k}","output_index":1,"call_id":"call_{k}","name":"get_weather","arguments":"{{\"city\":\"Paris\"}}"}}"#))
        }
        5 => (false, format!(r#"{{"type":"response.done","event_id":"e","response":{{"id":"resp_{r}","object":"realtime.response","status":"completed","output":[],"usage":{{"total_tokens":15,"input_tokens":10,"output_tokens":5,"input_token_details":{{"text_tokens":4,"audio_tokens":6}},"output_token_details":{{"text_tokens":2,"audio_tokens":3}}}}}}}}"#)),
        6 => (false, r#"{"type":"input_audio_buffer.speech_started","event_id":"e","audio_start_ms":0,"item_id":"u1"}"#.to_owned()),
        7 => (false, r#"{"type":"error","event_id":"e","error":{"type":"invalid_request_error","message":"x"}}"#.to_owned()),
        8 => (true, r#"{"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":"AAAAAAAA"}}}"#.to_owned()),
        9 => (true, r#"{"realtimeInput":{"activityStart":{}}}"#.to_owned()),
        10 => (true, r#"{"realtimeInput":{"activityEnd":{}}}"#.to_owned()),
        11 => (true, format!(r#"{{"toolResponse":{{"functionResponses":[{{"id":"call_{}","name":"get_weather","response":{{"ok":true}}}}]}}}}"#, *calls)),
        12 => (true, r#"{"clientContent":{"turns":[{"role":"user","parts":[{"text":"hi"}]}],"turnComplete":true}}"#.to_owned()),
        _ => (true, r#"{"realtimeInput":{"text":"hi"}}"#.to_owned()),
    }
}

/// Both bridges under [`CASES`] random interleavings from [`SEED`] (each ready first, then
/// [`STEPS`] events, then one ending: the ceiling, the member gone, or the caller gone, and the
/// member still talking after it): every synthesized frame documented, the caller stream's
/// invariants kept, nothing said after the close.
#[test]
fn interleaved_far_and_caller_events_keep_both_bridges_documented_and_their_invariants() {
    let docs = Docs::new();
    let mut rng = Rng(SEED);
    let mut faults = Vec::new();
    for case in 0..CASES {
        for live_caller in [false, true] {
            let (door, upstream) = if live_caller {
                (Door::Gemini, OPENAI_REALTIME)
            } else {
                (Door::Realtime, GEMINI_LIVE)
            };
            let mut rig = Rig::new(door, upstream);
            if live_caller {
                rig.caller(br#"{"setup":{"model":"models/gpt-realtime-test"}}"#);
                rig.far(
                    br#"{"type":"session.updated","event_id":"e1","session":{"type":"realtime"}}"#,
                );
            } else {
                rig.caller(br#"{"type":"session.update","session":{"type":"realtime"}}"#);
                rig.far(br#"{"setupComplete":{}}"#);
            }
            let (mut resp, mut calls) = (0, 0);
            let mut script = Vec::new();
            for _ in 0..STEPS {
                let (from_caller, frame) = if live_caller {
                    live_on_openai_event(&mut rng, &mut resp, &mut calls)
                } else {
                    openai_on_live_event(&mut rng, &mut calls)
                };
                script.push(frame.clone());
                if rig.ended || rig.closed() {
                    break;
                }
                if from_caller {
                    rig.caller(frame.as_bytes());
                } else {
                    rig.far(frame.as_bytes());
                }
            }
            let ending = rng.below(3);
            match ending {
                0 => rig.ceiling(),
                1 => rig.far_gone(),
                _ => rig.end(),
            }
            if live_caller {
                rig.far(br#"{"type":"response.created","event_id":"e","response":{"id":"resp_after","object":"realtime.response","status":"in_progress","output":[]}}"#);
            } else {
                rig.far(br#"{"serverContent":{"modelTurn":{"parts":[{"text":"after"}]}}}"#);
            }
            let found: Vec<String> = rig
                .faults(&docs)
                .into_iter()
                .chain(rig.stream_faults(ending == 0 && !rig.ended))
                .collect();
            if !found.is_empty() {
                faults.push(format!(
                    "case {case} ({door:?} on {upstream}, ending {ending}): {}\n  script: {script:?}",
                    found.join("; ")
                ));
            }
        }
    }
    assert!(
        faults.is_empty(),
        "{} of {} cases failed (seed {SEED:#x}):\n{}",
        faults.len(),
        CASES * 2,
        faults.join("\n")
    );
}

// ---------------------------------------------------------------------------------------------
// The conformance inventory
// ---------------------------------------------------------------------------------------------

/// The OpenAI-facing pairs the third-party conformance job validates, caller first.
const OPENAI_PAIRS: [&str; 4] = [
    "openai-gemini",
    "gemini-openai",
    "twilio-openai",
    "openai-openai",
];

/// The inventory as the bridges write it: relative path -> content.
fn inventory() -> BTreeMap<String, String> {
    let corpus = synthetic();
    let mut files = BTreeMap::new();
    let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in served_rows() {
        let pair = format!("{}-{}", short(&row.caller), short(&row.upstream));
        if !OPENAI_PAIRS.contains(&pair.as_str()) {
            continue;
        }
        let mut sessions = Vec::new();
        let (caller, far) = sources(&row, &corpus, &[])[0];
        let mut rig = replay(&row, caller, far);
        rig.ceiling();
        sessions.push(("ga-corpus".to_owned(), rig.openai_lines()));
        let (text, _) = case_doc(&row.case);
        let scripts: CaseScripts = serde_json::from_str(&text).expect("the case scripts read");
        let (rig, _) = run_case(&row, &scripts);
        sessions.push((format!("xdialect-{}", row.case), rig.openai_lines()));
        for (session, lines) in sessions {
            assert!(!lines.is_empty(), "{pair}/{session} wrote no OpenAI frame");
            files.insert(
                format!("{pair}/{session}/transcript.jsonl"),
                lines.join("\n") + "\n",
            );
            index.entry(pair.clone()).or_default().push(session);
        }
    }
    assert_eq!(
        index.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        OPENAI_PAIRS.into_iter().collect(),
        "every OpenAI-facing pair has sessions"
    );
    let index = serde_json::to_string_pretty(&index).expect("the index serializes") + "\n";
    files.insert("index.json".to_owned(), index);
    files
}

/// The committed conformance inventory is the bridges' own output, frame for frame, and nothing
/// else is under it. `BUSBAR_BLESS_REPLAYS=1` rewrites it.
#[test]
fn the_openai_replay_inventory_is_the_bridges_own_output() {
    let base = root().join("testing/voice-capture/replays/openai");
    let want = inventory();
    if std::env::var_os("BUSBAR_BLESS_REPLAYS").is_some() {
        let _ = std::fs::remove_dir_all(&base);
        for (rel, content) in &want {
            let path = base.join(rel);
            std::fs::create_dir_all(path.parent().expect("a file has a directory"))
                .expect("the inventory directory is writable");
            std::fs::write(&path, content).expect("the inventory is writable");
        }
    }
    let mut present = Vec::new();
    files_under(&base, &mut present);
    let present: BTreeSet<String> = present
        .iter()
        .map(|p| {
            p.strip_prefix(&base)
                .expect("under the inventory")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let mut faults = Vec::new();
    for rel in present.difference(&want.keys().cloned().collect()) {
        faults.push(format!("{rel}: not a bridge output"));
    }
    for (rel, content) in &want {
        match std::fs::read_to_string(base.join(rel)) {
            Ok(found) if found == *content => {}
            Ok(_) => faults.push(format!(
                "{rel}: differs from the bridges' output:\n{content}"
            )),
            Err(_) => faults.push(format!("{rel}: missing; the bridges write:\n{content}")),
        }
    }
    assert!(
        faults.is_empty(),
        "testing/voice-capture/replays/openai is not the bridges' output (rerun with \
         BUSBAR_BLESS_REPLAYS=1 after a deliberate change and commit it):\n{}",
        faults.join("\n")
    );
}

#[test]
fn response_invariant_checker_rejects_deltas_for_unopened_or_closed_content_parts() {
    use serde_json::json;

    let open_seq = [
        json!({"type": "response.created", "response": {"id": "r1"}}),
        json!({"type": "response.output_item.added", "response_id": "r1", "item": {"id": "i1"}}),
        json!({"type": "response.content_part.added", "response_id": "r1", "item_id": "i1", "content_index": 0}),
    ];

    // Valid content delta, done, and function_call_arguments without content_index pass cleanly.
    let mut ok = Responses::default();
    let valid = [
        open_seq[0].clone(),
        open_seq[1].clone(),
        open_seq[2].clone(),
        json!({"type": "response.output_audio.delta", "response_id": "r1", "item_id": "i1", "content_index": 0, "delta": "AAAA"}),
        json!({"type": "response.output_audio.done", "response_id": "r1", "item_id": "i1", "content_index": 0}),
        json!({"type": "response.content_part.done", "response_id": "r1", "item_id": "i1", "content_index": 0}),
        json!({"type": "response.output_item.done", "response_id": "r1", "item": {"id": "i1"}}),
        json!({"type": "response.output_item.added", "response_id": "r1", "item": {"id": "fc1"}}),
        json!({"type": "response.function_call_arguments.delta", "response_id": "r1", "item_id": "fc1", "delta": "{}"}),
        json!({"type": "response.function_call_arguments.done", "response_id": "r1", "item_id": "fc1", "arguments": "{}"}),
        json!({"type": "response.output_item.done", "response_id": "r1", "item": {"id": "fc1"}}),
        json!({"type": "response.done", "response": {"id": "r1"}}),
    ];
    for (n, ev) in valid.iter().enumerate() {
        ok.see(n, ev);
    }
    ok.finish();
    assert!(ok.faults.is_empty(), "{:?}", ok.faults);

    // Unopened content_index 1 while only 0 is open must fault.
    let mut wrong_index = Responses::default();
    for (n, ev) in open_seq.iter().enumerate() {
        wrong_index.see(n, ev);
    }
    wrong_index.see(
        3,
        &json!({"type": "response.output_audio.delta", "response_id": "r1", "item_id": "i1", "content_index": 1, "delta": "AAAA"}),
    );
    assert!(
        wrong_index
            .faults
            .iter()
            .any(|f| f.contains("part 1 of item i1, not open")),
        "{:?}",
        wrong_index.faults
    );

    // Delta emitted after content_part.done while the item remains open must fault.
    let mut after_close = Responses::default();
    for (n, ev) in open_seq.iter().enumerate() {
        after_close.see(n, ev);
    }
    after_close.see(
        3,
        &json!({"type": "response.content_part.done", "response_id": "r1", "item_id": "i1", "content_index": 0}),
    );
    after_close.see(
        4,
        &json!({"type": "response.output_text.delta", "response_id": "r1", "item_id": "i1", "content_index": 0, "delta": "late"}),
    );
    assert!(
        after_close
            .faults
            .iter()
            .any(|f| f.contains("part 0 of item i1, not open")),
        "{:?}",
        after_close.faults
    );

    // Content delta missing content_index altogether must fault.
    let mut missing_index = Responses::default();
    for (n, ev) in open_seq.iter().enumerate() {
        missing_index.see(n, ev);
    }
    missing_index.see(
        3,
        &json!({"type": "response.output_text.delta", "response_id": "r1", "item_id": "i1", "delta": "hi"}),
    );
    assert!(
        missing_index
            .faults
            .iter()
            .any(|f| f.contains("missing content_index")),
        "{:?}",
        missing_index.faults
    );
}
