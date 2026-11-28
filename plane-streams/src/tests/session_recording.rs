// SPDX-License-Identifier: Apache-2.0
//! Capture the observable results of the session tests while their normal assertions run.
//! STREAMS_RECORD_DIR writes one JSONL file per case into a fresh artifact directory.
//! STREAMS_REPLAY_DIR compares each case with its recorded file, including its last step.
//! Frame and ABI audit bytes use padded base64 so binary and malformed inputs survive.

use crate::media::base64_encode;
use crate::session::TurnCounters;
use crate::session_pump::Outbound;
use crate::session_unit::{CumulativeUnits, Plan};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;

enum Trace {
    Record(Recording),
    Replay(std::io::Lines<BufReader<std::fs::File>>),
}

// Publish only complete cases. Parallel tests write separate files and a failed
// assertion leaves the published golden alone.
struct Recording {
    out: BufWriter<std::fs::File>,
    partial: PathBuf,
    destination: PathBuf,
}

impl Recording {
    fn new(destination: PathBuf) -> Self {
        let partial = destination.with_extension(format!("{}.partial", std::process::id()));
        let out = std::fs::File::create_new(&partial)
            .unwrap_or_else(|e| panic!("{}: {e}", partial.display()));
        Self {
            out: BufWriter::new(out),
            partial,
            destination,
        }
    }

    fn finish(&mut self) {
        self.out.flush().expect("flush session recording");
        std::fs::hard_link(&self.partial, &self.destination)
            .unwrap_or_else(|e| panic!("publish {}: {e}", self.destination.display()));
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.partial);
    }
}

thread_local! {
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
}

// These are the counters incremented by the frame reader, splice and render paths.
fn operations() -> BTreeMap<&'static str, usize> {
    use crate::counts::*;
    use crate::counts_read::get;
    [
        ("head_reads", &HEAD_READS),
        ("lite_reads", &LITE_READS),
        ("base64_lens", &BASE64_LENS),
        ("blob_lens", &BLOB_LENS),
        ("sid_escapes", &SID_ESCAPES),
        ("splice_copies", &SPLICE_COPIES),
    ]
    .map(|(name, counter)| (name, get(counter)))
    .into()
}

pub(crate) struct Case(Option<BTreeMap<&'static str, usize>>);

impl Case {
    pub(crate) fn open(marker: &str) -> Self {
        let name = marker
            .strip_suffix("::recording_case")
            .expect("test marker");
        let name = name.replace("::", ".");
        let trace = match (
            std::env::var_os("STREAMS_RECORD_DIR"),
            std::env::var_os("STREAMS_REPLAY_DIR"),
        ) {
            (None, None) => None,
            (Some(dir), None) => {
                let dir = PathBuf::from(dir);
                std::fs::create_dir_all(&dir).expect("create recording directory");
                Some(Trace::Record(Recording::new(
                    dir.join(format!("{name}.jsonl")),
                )))
            }
            (None, Some(dir)) => {
                let path = PathBuf::from(dir).join(format!("{name}.jsonl"));
                let file = std::fs::File::open(&path)
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                Some(Trace::Replay(BufReader::new(file).lines()))
            }
            _ => panic!("select one recording or replay directory"),
        };
        let before = trace.as_ref().map(|_| operations());
        TRACE.with(|slot| assert!(slot.replace(trace).is_none()));
        Case(before)
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let trace = TRACE.with(RefCell::take);
        if std::thread::panicking() {
            return;
        }
        let Some(before) = self.0.take() else { return };
        let mut counts = operations();
        for (name, count) in &mut counts {
            *count -= before[name];
        }
        match trace.expect("active session recording") {
            Trace::Record(mut recording) => {
                serde_json::to_writer(&mut recording.out, &json!({"operations":counts}))
                    .expect("write final counters");
                recording
                    .out
                    .write_all(b"\n")
                    .expect("finish session recording");
                recording.finish();
            }
            Trace::Replay(mut lines) => {
                let line = lines
                    .next()
                    .expect("missing final counters")
                    .expect("read final counters");
                let end: Value = serde_json::from_str(&line).expect("decode final counters");
                let limits = end["operations"].as_object().expect("expected session end");
                assert_eq!(limits.len(), counts.len());
                for (name, count) in counts {
                    let limit = limits[name].as_u64().expect("recorded operation count");
                    assert!(
                        count as u64 <= limit,
                        "{name} increased from {limit} to {count}"
                    );
                }
                assert!(lines.next().is_none(), "session ended before its golden");
            }
        }
    }
}

macro_rules! session_case {
    () => {{
        fn recording_case() {}
        $crate::tests::session_recording::Case::open(std::any::type_name_of_val(&recording_case))
    }};
}
pub(crate) use session_case;

pub(crate) fn row(value: impl FnOnce() -> Value) {
    TRACE.with_borrow_mut(|trace| match trace {
        Some(Trace::Record(recording)) => {
            serde_json::to_writer(&mut recording.out, &value()).expect("encode session step");
            recording.out.write_all(b"\n").expect("write session step");
        }
        Some(Trace::Replay(lines)) => {
            let line = lines
                .next()
                .expect("extra session step")
                .expect("read session step");
            let expected: Value = serde_json::from_str(&line).expect("decode session step");
            assert_eq!(value(), expected, "session step differs from its golden");
        }
        None => {}
    });
}

pub(crate) fn unit_step(op: &str, input: &[u8], plan: &Plan, units: CumulativeUnits) {
    row(|| {
        json!({
            "op": op, "input": base64_encode(input),
            "to_far": plan.to_far_end.iter().map(|f| base64_encode(f)).collect::<Vec<_>>(),
            "to_caller": plan.to_caller.iter().map(|f| base64_encode(f)).collect::<Vec<_>>(),
            "audit": base64_encode(&plan.audit), "units": units.totals, "end": plan.end,
        })
    });
}

pub(crate) fn pump_step(op: &str, input: &[u8], out: &Outbound, turn: TurnCounters) {
    row(|| {
        json!({
            "op": op, "input": base64_encode(input),
            "to_far": out.upstream.iter().map(|f| base64_encode(&f.0)).collect::<Vec<_>>(),
            "to_caller": out.downlink.iter().map(|f| base64_encode(&f.0)).collect::<Vec<_>>(),
            "open_units": crate::session::class_amounts(None, turn),
        })
    });
}
