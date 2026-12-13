//! Instrumentation coverage gaps reported by workers (`instrumentationGaps` in the worker result).
//!
//! A class the agent could not instrument runs with no scheduling points, so interleavings inside it are
//! never explored. Gaps are persisted next to `run.json` (`instrumentation_gaps.json`) and also kept in a
//! process-local index keyed by run id, because `rewind check` prunes passing run directories before it
//! prints its summary and must still be able to report every gap it saw.

use crate::schema::{InstrumentationGaps, RunRecord};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// File name of the per-run gap sidecar written next to `run.json`.
pub const INSTRUMENTATION_GAPS_FILENAME: &str = "instrumentation_gaps.json";

/// Upper bound on run ids kept in the process-local index (long-lived MCP servers).
const MAX_INDEXED_RUNS: usize = 4096;

fn index() -> &'static Mutex<HashMap<String, InstrumentationGaps>> {
    static INDEX: OnceLock<Mutex<HashMap<String, InstrumentationGaps>>> = OnceLock::new();
    INDEX.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Records the gaps of one finished run: sidecar file in `run_dir` plus the in-process index.
pub fn note_run_gaps(run_id: &str, run_dir: &Path, gaps: &InstrumentationGaps) {
    if gaps.gaps.is_empty() && gaps.count == 0 {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(gaps) {
        let _ = std::fs::write(run_dir.join(INSTRUMENTATION_GAPS_FILENAME), bytes);
    }
    if let Ok(mut idx) = index().lock() {
        if idx.len() >= MAX_INDEXED_RUNS {
            idx.clear();
        }
        idx.insert(run_id.to_string(), gaps.clone());
    }
}

/// Gaps of a run, from the in-process index or else from its sidecar file.
pub fn gaps_for_run(run_id: &str, run_dir: Option<&Path>) -> Option<InstrumentationGaps> {
    if let Some(g) = index().lock().ok().and_then(|idx| idx.get(run_id).cloned()) {
        return Some(g);
    }
    let path = run_dir?.join(INSTRUMENTATION_GAPS_FILENAME);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Aggregate coverage over a batch of runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageSummary {
    /// Runs that reported at least one gap.
    pub runs_with_gaps: usize,
    /// Classes left entirely uninstrumented (binary names, sorted).
    pub uninstrumented_classes: Vec<String>,
    /// Subset of `uninstrumented_classes` that belong to the application under test.
    pub application_classes: Vec<String>,
    /// Classes instrumented at reduced granularity.
    pub degraded_classes: Vec<String>,
}

impl CoverageSummary {
    pub fn is_empty(&self) -> bool {
        self.runs_with_gaps == 0
    }

    /// One-line human summary, e.g.
    /// `2 class(es) could not be instrumented: a.B, c.D; interleavings inside them were not explored`.
    pub fn uninstrumented_line(&self) -> Option<String> {
        if self.uninstrumented_classes.is_empty() {
            return None;
        }
        Some(format!(
            "{} class(es) could not be instrumented: {}; interleavings inside them were not explored",
            self.uninstrumented_classes.len(),
            join_capped(&self.uninstrumented_classes, 5)
        ))
    }

    /// One-line summary of granularity downgrades, if any.
    pub fn degraded_line(&self) -> Option<String> {
        if self.degraded_classes.is_empty() {
            return None;
        }
        Some(format!(
            "{} class(es) instrumented at reduced (sync) granularity: {}",
            self.degraded_classes.len(),
            join_capped(&self.degraded_classes, 5)
        ))
    }
}

fn join_capped(items: &[String], cap: usize) -> String {
    let mut out = items.iter().take(cap).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > cap {
        out.push_str(&format!(", ... (+{} more)", items.len() - cap));
    }
    out
}

/// Summarizes the gaps of `records`, resolving run directories through `run_dir_of`.
pub fn summarize<'a, F>(records: impl IntoIterator<Item = &'a RunRecord>, run_dir_of: F) -> CoverageSummary
where
    F: Fn(&str) -> Option<std::path::PathBuf>,
{
    let mut summary = CoverageSummary::default();
    let mut uninstrumented = BTreeSet::new();
    let mut application = BTreeSet::new();
    let mut degraded = BTreeSet::new();
    for rec in records {
        let dir = run_dir_of(&rec.run_id);
        let Some(gaps) = gaps_for_run(&rec.run_id, dir.as_deref()) else {
            continue;
        };
        if gaps.gaps.is_empty() && gaps.count == 0 {
            continue;
        }
        summary.runs_with_gaps += 1;
        for g in &gaps.gaps {
            let name = g.class_name.replace('/', ".");
            if g.is_uninstrumented() {
                if g.application {
                    application.insert(name.clone());
                }
                uninstrumented.insert(name);
            } else {
                degraded.insert(name);
            }
        }
    }
    summary.uninstrumented_classes = uninstrumented.into_iter().collect();
    summary.application_classes = application.into_iter().collect();
    summary.degraded_classes = degraded.into_iter().collect();
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::InstrumentationGap;

    fn gap(class: &str, kind: &str, application: bool) -> InstrumentationGap {
        InstrumentationGap {
            class_name: class.to_string(),
            kind: kind.to_string(),
            reason: "transform_error: x".to_string(),
            phase: "target".to_string(),
            code_source: "dir".to_string(),
            application,
        }
    }

    #[test]
    fn instrumentation_gaps_parse_from_agent_json_and_summarize() {
        let raw = r#"{"status":"error","exitCode":1,"steps":3,"virtualTimeNs":0,"eventCount":4,
            "eventHash":"h","failure":{"kind":"instrumentation_abort","message":"m"},
            "instrumentationGaps":{"count":3,"gaps":[
              {"class":"com/acme/A","kind":"uninstrumented","reason":"transform_error: e","phase":"target","codeSource":"dir","application":true},
              {"class":"io/lib/B","kind":"uninstrumented","reason":"reentrant_load","phase":"setup","codeSource":"jar","application":false},
              {"class":"com/acme/C","kind":"degraded","reason":"method_too_large","phase":"pre_session","codeSource":"dir","application":true}]}}"#;
        let wr: crate::schema::WorkerResult = serde_json::from_str(raw).unwrap();
        let gaps = wr.instrumentation_gaps.expect("gaps parsed");
        assert_eq!(gaps.count, 3);
        assert_eq!(gaps.gaps[0].class_name, "com/acme/A");

        let tmp = tempfile::tempdir().unwrap();
        note_run_gaps("cov-run-1", tmp.path(), &gaps);
        assert!(tmp.path().join(INSTRUMENTATION_GAPS_FILENAME).is_file());

        let rec: RunRecord = serde_json::from_value(serde_json::json!({
            "formatVersion": 1, "runId": "cov-run-1", "runtime": "jvm", "runtimeVersion": "17",
            "target": "t", "command": [], "inputsHash": "", "strategy": "pct", "seed": 1, "depth": 3,
            "maxSteps": 10, "timeoutVirtualNs": 0, "parentRunId": null, "forkFromStep": null,
            "status": "error", "exitCode": 1, "steps": 3, "virtualTimeNs": 0, "eventCount": 4,
            "eventHash": "h", "failure": null, "startedAtUtc": "", "durationMs": 0
        }))
        .unwrap();
        let mut other = rec.clone();
        other.run_id = "cov-run-without-gaps".to_string();
        let s = summarize([&rec, &other], |_| None);
        assert_eq!(s.runs_with_gaps, 1);
        assert_eq!(s.uninstrumented_classes, vec!["com.acme.A", "io.lib.B"]);
        assert_eq!(s.application_classes, vec!["com.acme.A"]);
        assert_eq!(s.degraded_classes, vec!["com.acme.C"]);
        assert_eq!(
            s.uninstrumented_line().unwrap(),
            "2 class(es) could not be instrumented: com.acme.A, io.lib.B; interleavings inside them were not explored"
        );
        assert!(s.degraded_line().unwrap().starts_with("1 class(es) instrumented at reduced"));
    }

    #[test]
    fn sidecar_is_read_when_index_has_no_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let gaps = InstrumentationGaps {
            count: 1,
            gaps: vec![gap("com/acme/Z", "uninstrumented", true)],
        };
        std::fs::write(
            tmp.path().join(INSTRUMENTATION_GAPS_FILENAME),
            serde_json::to_vec(&gaps).unwrap(),
        )
        .unwrap();
        let got = gaps_for_run("cov-never-indexed", Some(tmp.path())).unwrap();
        assert_eq!(got, gaps);
        assert!(gaps_for_run("cov-never-indexed-2", None).is_none());
        assert!(CoverageSummary::default().uninstrumented_line().is_none());
    }
}
