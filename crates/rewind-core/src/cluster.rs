//! Failure clustering by normalized stack signature and ordering-predicate correlation.

use crate::schema::{
    classify_outcome, CanonicalEvent, EventKind, FailureInfo, OutcomeBreakdown, OutcomeClass,
    RunRecord,
};
use crate::store::RunStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

const MAX_TOP_FRAMES: usize = 3;
const MAX_SITES_PER_RUN: usize = 256;
const TAIL_EVENTS_READ_BYTES: u64 = 256 * 1024;
const BULKY_EVENTS_SIZE_BYTES: u64 = 1024 * 1024;

fn is_false(b: &bool) -> bool {
    !*b
}

/// Group of failing runs sharing an exception type, normalized top stack frames, and deciding location.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureCluster {
    pub cluster_id: String,
    pub exception_type: String,
    pub normalized_top_frames: Vec<String>,
    pub deciding_step_loc: String,
    pub count: usize,
    pub run_ids: Vec<String>,
    pub sample_message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub perturbation_induced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perturbation_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_matched: Option<bool>,
}

/// Correlation score of event-site ordering `(site_a < site_b)` against run failure.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderingPredicateScore {
    pub site_a: String,
    pub site_b: String,
    pub predicate: String,
    pub score: f64,
    pub p_fail_given_a_before_b: f64,
    pub p_fail_given_b_before_a: f64,
    pub a_before_b_pass: usize,
    pub a_before_b_fail: usize,
    pub b_before_a_pass: usize,
    pub b_before_a_fail: usize,
    pub support: usize,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Complete clustering and ordering-predicate correlation report.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterReport {
    pub summary: String,
    pub total_runs: usize,
    pub passing_runs: usize,
    pub failing_runs: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub harness_errors: usize,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
    pub distinct_bugs: usize,
    pub clusters: Vec<FailureCluster>,
    pub ordering_predicates: Vec<OrderingPredicateScore>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub perturbation_induced_failures: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub original_race_failures: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub signature_matched_runs: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unmatched_failures: usize,
}

fn is_word_boundary_before(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    !prev.is_ascii_alphanumeric() && prev != '_'
}

fn match_ascii_ci_at(chars: &[char], idx: usize, pat: &str) -> bool {
    let pat_chars: Vec<char> = pat.chars().collect();
    if idx + pat_chars.len() > chars.len() {
        return false;
    }
    for (k, pc) in pat_chars.iter().enumerate() {
        if !chars[idx + k].eq_ignore_ascii_case(pc) {
            return false;
        }
    }
    true
}

/// Normalize a stack frame or diagnostic line by stripping `:line`, `@hex`, `0xHEX`,
/// and thread/instance numbers so equivalent failures cluster together.
pub fn normalize_stack_frame(line: &str) -> String {
    let chars: Vec<char> = line.trim().chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut i = 0usize;

    while i < chars.len() {
        // Strip `@<hex>` (e.g. `Obj@7f3a12b0`).
        if chars[i] == '@' && i + 1 < chars.len() && chars[i + 1].is_ascii_hexdigit() {
            i += 1;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }

        // Strip `0x<hex>` object addresses.
        if chars[i] == '0'
            && i + 2 < chars.len()
            && (chars[i + 1] == 'x' || chars[i + 1] == 'X')
            && chars[i + 2].is_ascii_hexdigit()
            && is_word_boundary_before(&chars, i)
        {
            i += 2;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }

        // Strip `:line` or `:line:col` (skip `::` module separators).
        if chars[i] == ':'
            && (i == 0 || chars[i - 1] != ':')
            && i + 1 < chars.len()
            && chars[i + 1].is_ascii_digit()
        {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < chars.len() && chars[j] == ':' && chars[j + 1].is_ascii_digit() {
                j += 1;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
            }
            i = j;
            continue;
        }

        // Strip `, line <digits>` or `line <digits>` in Python stack frames.
        if is_word_boundary_before(&chars, i) && match_ascii_ci_at(&chars, i, "line ") {
            let mut j = i + 5;
            while j < chars.len() && chars[j] == ' ' {
                j += 1;
            }
            if j < chars.len() && chars[j].is_ascii_digit() {
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                out.push_str("line");
                i = j;
                continue;
            }
        }

        // Strip `#<digits>` instance numbers (e.g. `Worker#12`).
        if chars[i] == '#' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }

        // Normalize `T<digits>` thread IDs at word boundaries.
        if chars[i] == 'T'
            && is_word_boundary_before(&chars, i)
            && i + 1 < chars.len()
            && chars[i + 1].is_ascii_digit()
        {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j == chars.len() || (!chars[j].is_ascii_alphanumeric() && chars[j] != '_') {
                out.push('T');
                i = j;
                continue;
            }
        }

        // Normalize `<prefix>-<digits>` or `<prefix> <digits>` for thread/pool/worker/instance.
        let mut matched_prefix = false;
        if is_word_boundary_before(&chars, i) {
            for prefix in ["thread", "worker", "pool", "instance"] {
                if match_ascii_ci_at(&chars, i, prefix) {
                    let plen = prefix.len();
                    if i + plen + 1 < chars.len()
                        && (chars[i + plen] == '-' || chars[i + plen] == ' ')
                        && chars[i + plen + 1].is_ascii_digit()
                    {
                        for k in 0..plen {
                            out.push(chars[i + k]);
                        }
                        let mut j = i + plen + 1;
                        while j < chars.len() && chars[j].is_ascii_digit() {
                            j += 1;
                        }
                        i = j;
                        matched_prefix = true;
                        break;
                    }
                }
            }
        }
        if matched_prefix {
            continue;
        }

        out.push(chars[i]);
        i += 1;
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_exception_type(failure: Option<&FailureInfo>, fallback_status: &str) -> String {
    let Some(f) = failure else {
        return fallback_status.to_string();
    };
    if f.kind == "timing_margin" {
        return "timing_margin".to_string();
    }
    let first_line = f.message.lines().next().unwrap_or("").trim();
    if let Some((head, _)) = first_line.split_once(':') {
        let candidate = head.trim();
        let looks_like_exc = !candidate.is_empty()
            && !candidate.contains(' ')
            && (candidate.ends_with("Error")
                || candidate.ends_with("Exception")
                || candidate.ends_with("Throwable")
                || candidate.ends_with("Panic")
                || candidate.contains('.'));
        if looks_like_exc {
            return candidate.to_string();
        }
    }
    if !f.kind.is_empty() {
        f.kind.clone()
    } else {
        fallback_status.to_string()
    }
}

fn looks_like_frame(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("at ")
        || t.starts_with("File ")
        || t.starts_with("Caused by:")
        || t.contains(".java:")
        || t.contains(".py:")
        || t.contains(".kt:")
        || t.contains(".scala:")
}

fn push_normalized_frame(frames: &mut Vec<String>, seen: &mut BTreeSet<String>, raw: &str) {
    let norm = normalize_stack_frame(raw);
    if !norm.is_empty() && seen.insert(norm.clone()) && frames.len() < MAX_TOP_FRAMES {
        frames.push(norm);
    }
}

fn extract_top_frames(
    failure: Option<&FailureInfo>,
    events: Option<&[CanonicalEvent]>,
) -> Vec<String> {
    let mut frames = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(f) = failure {
        if let Some(loc) = &f.location {
            let formatted = match &loc.function {
                Some(func) if !func.is_empty() => format!("{} ({func})", loc.file),
                _ => loc.file.clone(),
            };
            push_normalized_frame(&mut frames, &mut seen, &formatted);
        }

        for line in f.message.lines() {
            if frames.len() >= MAX_TOP_FRAMES {
                break;
            }
            if looks_like_frame(line) {
                push_normalized_frame(&mut frames, &mut seen, line);
            }
        }
    }

    if frames.is_empty() {
        if let Some(evs) = events {
            let fail_step = failure.and_then(|f| f.step);
            let fail_thread = failure.and_then(|f| f.thread.as_deref());
            let mut candidates: Vec<&CanonicalEvent> = evs
                .iter()
                .filter(|e| {
                    !e.loc.is_empty()
                        && !matches!(e.kind, EventKind::RunStart | EventKind::RunEnd)
                        && fail_step.is_none_or(|s| e.step <= s)
                        && fail_thread.is_none_or(|t| e.tid == t)
                })
                .collect();
            candidates.reverse();
            for ev in candidates {
                push_normalized_frame(&mut frames, &mut seen, &ev.loc);
                if frames.len() >= MAX_TOP_FRAMES {
                    break;
                }
            }
        }
    }

    frames
}

fn load_run_events_if_present(store: &RunStore, run_id: &str) -> Option<Vec<CanonicalEvent>> {
    let (_, run_dir) = store.resolve_run(run_id).ok()?;
    let (events, _) = store.read_run_events(&run_dir).ok()?;
    Some(events)
}

pub(crate) fn extract_top_frames_from_failure(failure: Option<&FailureInfo>) -> Vec<String> {
    extract_top_frames(failure, None)
}

fn read_tail_events_for_frames(
    events_path: &std::path::Path,
    file_len: u64,
) -> Option<Vec<CanonicalEvent>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(events_path).ok()?;
    let start_offset = file_len.saturating_sub(TAIL_EVENTS_READ_BYTES);
    file.seek(SeekFrom::Start(start_offset)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start_offset > 0 {
        // Discard potentially partial first line when seeking mid-file.
        lines.next();
    }
    let mut events = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<CanonicalEvent>(line) {
            events.push(ev);
        }
    }
    Some(events)
}

/// Compute the deterministic failure cluster key `(exception_type, top_frames, deciding_loc)`
/// while avoiding full deserialization of bulky `events.jsonl` traces when possible.
pub(crate) fn compute_failure_cluster_key(
    store: &RunStore,
    rec: &RunRecord,
    deciding_loc: Option<&str>,
) -> (String, Vec<String>, String) {
    let exception_type = extract_exception_type(rec.failure.as_ref(), &rec.status.to_string());
    let mut top_frames = extract_top_frames(rec.failure.as_ref(), None);
    if top_frames.is_empty() {
        if let Ok((_, run_dir)) = store.resolve_run(&rec.run_id) {
            let events_path = run_dir.join("events.jsonl");
            if events_path.is_file() {
                let events = match std::fs::metadata(&events_path) {
                    Ok(meta) if meta.len() > BULKY_EVENTS_SIZE_BYTES => {
                        read_tail_events_for_frames(&events_path, meta.len())
                    }
                    _ => store.read_run_events(&run_dir).ok().map(|(evs, _)| evs),
                };
                top_frames = extract_top_frames(rec.failure.as_ref(), events.as_deref());
            } else {
                let fallback_path = run_dir.join(".cluster_frames.json");
                if let Ok(bytes) = std::fs::read(&fallback_path) {
                    if let Ok(frames) = serde_json::from_slice::<Vec<String>>(&bytes) {
                        top_frames = frames;
                    }
                }
            }
        }
    }

    let deciding_loc_str = deciding_loc
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            rec.failure
                .as_ref()
                .and_then(|f| f.location.as_ref())
                .map(|loc| match loc.line {
                    Some(l) => format!("{}:{l}", loc.file),
                    None => loc.file.clone(),
                })
        })
        .unwrap_or_default();

    (exception_type, top_frames, deciding_loc_str)
}

#[derive(Default)]
struct PairCounts {
    ab_pass: usize,
    ab_fail: usize,
    ba_pass: usize,
    ba_fail: usize,
}

fn compute_ordering_predicates(
    store: &RunStore,
    records: &[RunRecord],
) -> Vec<OrderingPredicateScore> {
    let mut pair_counts: BTreeMap<(String, String), PairCounts> = BTreeMap::new();

    for rec in records {
        let outcome = classify_outcome(rec);
        if !outcome.is_valid_run() {
            continue;
        }
        let Some(events) = load_run_events_if_present(store, &rec.run_id) else {
            continue;
        };

        let mut first_pos: BTreeMap<String, usize> = BTreeMap::new();
        for (idx, ev) in events.iter().enumerate() {
            if ev.step == 0 || matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd) {
                continue;
            }
            let site = if !ev.loc.is_empty() {
                ev.loc.as_str()
            } else if !ev.res.is_empty() {
                ev.res.as_str()
            } else {
                continue;
            };
            if !first_pos.contains_key(site) {
                if first_pos.len() >= MAX_SITES_PER_RUN {
                    continue;
                }
                first_pos.insert(site.to_string(), idx);
            }
        }

        let sites: Vec<(String, usize)> = first_pos.into_iter().collect();
        let is_pass = outcome == OutcomeClass::TargetPass;

        for i in 0..sites.len() {
            for j in (i + 1)..sites.len() {
                // `BTreeMap` iteration guarantees `sites[i].0 < sites[j].0`.
                let (ref site_a, pos_a) = sites[i];
                let (ref site_b, pos_b) = sites[j];
                let entry = pair_counts
                    .entry((site_a.clone(), site_b.clone()))
                    .or_default();
                if pos_a < pos_b {
                    if is_pass {
                        entry.ab_pass += 1;
                    } else {
                        entry.ab_fail += 1;
                    }
                } else if pos_b < pos_a {
                    if is_pass {
                        entry.ba_pass += 1;
                    } else {
                        entry.ba_fail += 1;
                    }
                }
            }
        }
    }

    let mut scores = Vec::new();
    for ((site_a, site_b), c) in pair_counts {
        let n_ab = c.ab_pass + c.ab_fail;
        let n_ba = c.ba_pass + c.ba_fail;
        if n_ab == 0 || n_ba == 0 {
            continue;
        }
        let p_ab = c.ab_fail as f64 / n_ab as f64;
        let p_ba = c.ba_fail as f64 / n_ba as f64;
        let score = p_ab - p_ba;
        let support = n_ab + n_ba;

        scores.push(OrderingPredicateScore {
            predicate: format!("{site_a} before {site_b}"),
            site_a,
            site_b,
            score,
            p_fail_given_a_before_b: p_ab,
            p_fail_given_b_before_a: p_ba,
            a_before_b_pass: c.ab_pass,
            a_before_b_fail: c.ab_fail,
            b_before_a_pass: c.ba_pass,
            b_before_a_fail: c.ba_fail,
            support,
        });
    }

    scores.sort_by(|x, y| {
        y.score
            .abs()
            .partial_cmp(&x.score.abs())
            .unwrap_or(Ordering::Equal)
            .then_with(|| y.support.cmp(&x.support))
            .then_with(|| x.site_a.cmp(&y.site_a))
            .then_with(|| x.site_b.cmp(&y.site_b))
    });
    scores
}

/// Group failing runs into distinct bug clusters and score ordering predicates across all runs.
pub fn cluster_runs(
    store: &RunStore,
    records: &[RunRecord],
    deciding_locs: &BTreeMap<String, String>,
) -> Result<ClusterReport> {
    let mut passing_runs = 0usize;
    let mut failing_runs = 0usize;
    let mut perturbation_induced_failures = 0usize;
    let mut original_race_failures = 0usize;
    let mut signature_matched_runs = 0usize;
    let mut unmatched_failures = 0usize;
    let mut outcome_breakdown = OutcomeBreakdown::default();

    type ClusterKey = (String, Vec<String>, String, bool, Option<String>);
    let mut grouped: BTreeMap<ClusterKey, (Vec<String>, String, Option<bool>)> = BTreeMap::new();

    for rec in records {
        let outcome = classify_outcome(rec);
        outcome_breakdown.add_outcome(outcome);
        match outcome {
            OutcomeClass::TargetPass => {
                passing_runs += 1;
                continue;
            }
            OutcomeClass::HarnessError
            | OutcomeClass::InstrumentationAbort
            | OutcomeClass::EnvironmentFailure
            | OutcomeClass::TargetNotReached => {
                continue;
            }
            OutcomeClass::TargetFailure => {
                failing_runs += 1;
            }
        }

        let is_perturbation_induced = rec.perturbation_induced == Some(true);
        if is_perturbation_induced {
            perturbation_induced_failures += 1;
        } else {
            original_race_failures += 1;
        }
        match rec.signature_matched {
            Some(true) => signature_matched_runs += 1,
            Some(false) => unmatched_failures += 1,
            None => {}
        }

        let sample_msg = rec
            .failure
            .as_ref()
            .map(|f| f.message.clone())
            .unwrap_or_default();

        let (exc, frames, dec_loc) = compute_failure_cluster_key(
            store,
            rec,
            deciding_locs.get(&rec.run_id).map(String::as_str),
        );
        let pert_kind = if is_perturbation_induced {
            rec.perturbation_kind.clone()
        } else {
            None
        };
        let key = (exc, frames, dec_loc, is_perturbation_induced, pert_kind);
        let entry = grouped
            .entry(key)
            .or_insert_with(|| (Vec::new(), sample_msg, None));
        entry.0.push(rec.run_id.clone());
        match (entry.2, rec.signature_matched) {
            (None, s) => entry.2 = s,
            (Some(a), Some(b)) => entry.2 = Some(a && b),
            (Some(_), None) => {}
        }
    }

    let mut raw_clusters: Vec<(ClusterKey, Vec<String>, String, Option<bool>)> = grouped
        .into_iter()
        .map(|(k, (mut run_ids, msg, sig_matched))| {
            run_ids.sort();
            (k, run_ids, msg, sig_matched)
        })
        .collect();

    raw_clusters.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    let clusters: Vec<FailureCluster> = raw_clusters
        .into_iter()
        .enumerate()
        .map(
            |(idx, ((exc, frames, dec_loc, perturbation_induced, perturbation_kind), run_ids, sample_message, signature_matched))| {
                FailureCluster {
                    cluster_id: format!("cluster-{}", idx + 1),
                    exception_type: exc,
                    normalized_top_frames: frames,
                    deciding_step_loc: dec_loc,
                    count: run_ids.len(),
                    run_ids,
                    sample_message,
                    perturbation_induced,
                    perturbation_kind,
                    signature_matched,
                }
            },
        )
        .collect();

    let distinct_bugs = clusters.len();
    let harness_errors = outcome_breakdown.harness_error;
    let other_invalid = outcome_breakdown.invalid_runs().saturating_sub(harness_errors);
    let mut summary = if harness_errors > 0 && other_invalid == 0 {
        format!("{distinct_bugs} distinct bugs across {failing_runs} failing seeds ({harness_errors} harness errors excluded)")
    } else if outcome_breakdown.invalid_runs() > 0 {
        format!(
            "{distinct_bugs} distinct bugs across {failing_runs} failing seeds ({} non-target runs excluded)",
            outcome_breakdown.invalid_runs()
        )
    } else {
        format!("{distinct_bugs} distinct bugs across {failing_runs} failing seeds")
    };
    if perturbation_induced_failures > 0 {
        summary.push_str(&format!(
            " ({perturbation_induced_failures} synthetic perturbation-induced, {original_race_failures} original-race)"
        ));
    }
    let ordering_predicates = compute_ordering_predicates(store, records);

    Ok(ClusterReport {
        summary,
        total_runs: records.len(),
        passing_runs,
        failing_runs,
        harness_errors,
        outcome_breakdown,
        distinct_bugs,
        clusters,
        ordering_predicates,
        perturbation_induced_failures,
        original_race_failures,
        signature_matched_runs,
        unmatched_failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::schema::{
        LocationInfo, PerturbationConfig, RunStatus, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
        DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    };
    use std::fs;
    use tempfile::tempdir;

    fn make_ev(step: u64, tid: &str, kind: EventKind, loc: &str, res: &str) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: "op".to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        }
    }

    fn seed_run(
        store: &RunStore,
        run_id: &str,
        seed: u64,
        status: RunStatus,
        failure: Option<FailureInfo>,
        events: Vec<CanonicalEvent>,
    ) -> RunRecord {
        let (id, dir) = store.allocate_run_dir(run_id).unwrap();
        let bytes = serialize_events(&events).unwrap();
        let event_hash = crate::events::compute_event_hash(&bytes);
        fs::write(dir.join("events.jsonl"), bytes).unwrap();
        let rec = RunRecord {
            format_version: 1,
            run_id: id,
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "Suite#test".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: events.len() as u64,
            virtual_time_ns: 0,
            event_count: events.len() as u64,
            event_hash,
            failure,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        };
        store.write_run_record(&dir, &rec).unwrap();
        rec
    }

    #[test]
    fn normalize_stack_frame_strips_lines_hex_and_thread_instance_ids() {
        let a = normalize_stack_frame("at com.acme.Worker.run(Worker.java:42) [Thread-3 @1a2b3c]");
        let b = normalize_stack_frame("at com.acme.Worker.run(Worker.java:99) [Thread-17 @deadbeef]");
        assert_eq!(a, b);
        assert_eq!(a, "at com.acme.Worker.run(Worker.java) [Thread ]");

        let py_a = normalize_stack_frame(
            "File \"src/app.py\", line 14, in handle (T2 worker-1 #4 <Obj at 0x7f12ab>)",
        );
        let py_b = normalize_stack_frame(
            "File \"src/app.py\", line 88, in handle (T9 worker-8 #19 <Obj at 0xdeadc0de>)",
        );
        assert_eq!(py_a, py_b);
        assert!(!py_a.contains("14"));
        assert!(!py_a.contains("0x7f12ab"));
    }

    #[test]
    fn cluster_runs_groups_two_bugs_across_five_failures_and_scores_ordering_predicates() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let fail_events_b_before_a = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T1", EventKind::MemWrite, "SiteB.java:20", "x"),
            make_ev(2, "T0", EventKind::MemRead, "SiteA.java:10", "x"),
        ];
        let fail_events_bug2 = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T1", EventKind::MemWrite, "SiteD.java:40", "y"),
            make_ev(2, "T0", EventKind::MemRead, "SiteC.java:30", "y"),
        ];
        let pass_events_a_before_b = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemRead, "SiteA.java:10", "x"),
            make_ev(2, "T1", EventKind::MemWrite, "SiteB.java:20", "x"),
        ];

        // Bug 1 across 3 failing seeds (line numbers/threads vary, normalized frames & deciding loc match)
        let f1 = seed_run(
            &store,
            "fail0001",
            1,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "exception".to_string(),
                message: "NullPointerException: null ref\nat Foo.run(Foo.java:10) [T1 @abc123]".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: Some(LocationInfo {
                    file: "Foo.java".to_string(),
                    line: Some(10),
                    function: Some("run".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_events_b_before_a.clone(),
        );
        let f2 = seed_run(
            &store,
            "fail0002",
            2,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "exception".to_string(),
                message: "NullPointerException: null ref\nat Foo.run(Foo.java:15) [T3 @def456]".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: Some(LocationInfo {
                    file: "Foo.java".to_string(),
                    line: Some(15),
                    function: Some("run".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_events_b_before_a.clone(),
        );
        let f3 = seed_run(
            &store,
            "fail0003",
            3,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "exception".to_string(),
                message: "NullPointerException: null ref\nat Foo.run(Foo.java:22) [T4 @789abc]".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: Some(LocationInfo {
                    file: "Foo.java".to_string(),
                    line: Some(22),
                    function: Some("run".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_events_b_before_a,
        );

        // Bug 2 across 2 failing seeds
        let f4 = seed_run(
            &store,
            "fail0004",
            4,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "AssertionError: bad sum\nat Bar.calc(Bar.java:40)".to_string(),
                step: Some(2),
                thread: Some("T1".to_string()),
                location: Some(LocationInfo {
                    file: "Bar.java".to_string(),
                    line: Some(40),
                    function: Some("calc".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_events_bug2.clone(),
        );
        let f5 = seed_run(
            &store,
            "fail0005",
            5,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "AssertionError: bad sum\nat Bar.calc(Bar.java:44)".to_string(),
                step: Some(2),
                thread: Some("T1".to_string()),
                location: Some(LocationInfo {
                    file: "Bar.java".to_string(),
                    line: Some(44),
                    function: Some("calc".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_events_bug2,
        );

        // 3 passing runs with SiteA before SiteB
        let p1 = seed_run(
            &store,
            "pass0001",
            10,
            RunStatus::Pass,
            None,
            pass_events_a_before_b.clone(),
        );
        let p2 = seed_run(
            &store,
            "pass0002",
            11,
            RunStatus::Pass,
            None,
            pass_events_a_before_b.clone(),
        );
        let p3 = seed_run(
            &store,
            "pass0003",
            12,
            RunStatus::Pass,
            None,
            pass_events_a_before_b,
        );

        let mut deciding_locs = BTreeMap::new();
        for id in ["fail0001", "fail0002", "fail0003"] {
            deciding_locs.insert(id.to_string(), "SiteB.java:20".to_string());
        }
        for id in ["fail0004", "fail0005"] {
            deciding_locs.insert(id.to_string(), "SiteD.java:40".to_string());
        }

        let records = vec![f1, f2, f3, f4, f5, p1, p2, p3];
        let report = cluster_runs(&store, &records, &deciding_locs).unwrap();

        assert_eq!(report.summary, "2 distinct bugs across 5 failing seeds");
        assert_eq!(report.distinct_bugs, 2);
        assert_eq!(report.failing_runs, 5);
        assert_eq!(report.passing_runs, 3);
        assert_eq!(report.clusters.len(), 2);
        assert_eq!(report.clusters[0].count, 3);
        assert_eq!(report.clusters[0].exception_type, "NullPointerException");
        assert_eq!(report.clusters[1].count, 2);
        assert_eq!(report.clusters[1].exception_type, "AssertionError");

        // Exact ordering-predicate score for SiteA.java:10 before SiteB.java:20:
        // P(fail | A<B) = 0/3 = 0.0; P(fail | B<A) = 3/3 = 1.0 => score = -1.0, support = 6.
        let ab = report
            .ordering_predicates
            .iter()
            .find(|p| p.site_a == "SiteA.java:10" && p.site_b == "SiteB.java:20")
            .unwrap();
        assert!((ab.score - (-1.0)).abs() < 1e-9);
        assert_eq!(ab.a_before_b_pass, 3);
        assert_eq!(ab.a_before_b_fail, 0);
        assert_eq!(ab.b_before_a_pass, 0);
        assert_eq!(ab.b_before_a_fail, 3);
        assert_eq!(ab.support, 6);

        let tm_failure = FailureInfo {
            kind: "timing_margin".to_string(),
            message: "AssertionError: expected fast response".to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        };
        assert_eq!(
            extract_exception_type(Some(&tm_failure), "fail"),
            "timing_margin"
        );
    }

    #[test]
    fn cluster_runs_excludes_harness_errors_from_clusters_and_ordering_predicates() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let fail_evs = vec![
            make_ev(1, "T0", EventKind::Step, "SiteB.java:20", "x"),
            make_ev(2, "T1", EventKind::Step, "SiteA.java:10", "x"),
        ];
        let pass_evs = vec![
            make_ev(1, "T0", EventKind::Step, "SiteA.java:10", "x"),
            make_ev(2, "T1", EventKind::Step, "SiteB.java:20", "x"),
        ];
        // Harness error has A before B (would dilute ordering predicate if not excluded!)
        let harness_evs = vec![
            make_ev(1, "T0", EventKind::Step, "SiteA.java:10", "x"),
            make_ev(2, "T1", EventKind::Step, "SiteB.java:20", "x"),
        ];

        let fail_rec = seed_run(
            &store,
            "fail01",
            1,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "AssertionError: bad".to_string(),
                step: Some(2),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            fail_evs,
        );
        let pass_rec = seed_run(&store, "pass01", 2, RunStatus::Pass, None, pass_evs);
        let harness_rec1 = seed_run(
            &store,
            "harness01",
            3,
            RunStatus::HarnessError,
            Some(FailureInfo {
                kind: "harness_spawn_failed".to_string(),
                message: "No module named 'rewindpy'".to_string(),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
            harness_evs.clone(),
        );
        let harness_rec2 = seed_run(
            &store,
            "harness02",
            4,
            RunStatus::HarnessError,
            Some(FailureInfo {
                kind: "harness_protocol_error".to_string(),
                message: "invalid .worker_result.json".to_string(),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
            harness_evs,
        );

        let report = cluster_runs(
            &store,
            &[fail_rec, pass_rec, harness_rec1, harness_rec2],
            &BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(report.total_runs, 4);
        assert_eq!(report.passing_runs, 1);
        assert_eq!(report.failing_runs, 1);
        assert_eq!(report.harness_errors, 2);
        assert_eq!(report.distinct_bugs, 1);
        assert_eq!(report.clusters.len(), 1);
        assert_eq!(report.clusters[0].count, 1);
        assert_eq!(
            report.summary,
            "1 distinct bugs across 1 failing seeds (2 harness errors excluded)"
        );

        let ab = report
            .ordering_predicates
            .iter()
            .find(|p| p.site_a == "SiteA.java:10" && p.site_b == "SiteB.java:20")
            .unwrap();
        assert_eq!(ab.a_before_b_fail, 0);
        assert_eq!(ab.a_before_b_pass, 1);
        assert_eq!(ab.b_before_a_fail, 1);
        assert_eq!(ab.b_before_a_pass, 0);
        assert!((ab.score - (-1.0)).abs() < 1e-9);
    }

    #[test]
    fn cluster_runs_classifies_all_six_outcome_classes_and_excludes_non_target_runs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let fail_evs = vec![
            make_ev(1, "T1", EventKind::Step, "SiteB.java:20", "x"),
            make_ev(2, "T0", EventKind::Step, "SiteA.java:10", "x"),
        ];
        let pass_evs = vec![
            make_ev(1, "T0", EventKind::Step, "SiteA.java:10", "x"),
            make_ev(2, "T1", EventKind::Step, "SiteB.java:20", "x"),
        ];

        let target_pass = seed_run(&store, "tp_01", 1, RunStatus::Pass, None, pass_evs.clone());
        let target_fail = seed_run(
            &store,
            "tf_01",
            2,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "AssertionError: race".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            fail_evs,
        );
        let instr_abort = seed_run(
            &store,
            "ia_01",
            3,
            RunStatus::UnmanagedError,
            Some(FailureInfo {
                kind: "unmanaged_error".to_string(),
                message: "unmanaged thread".to_string(),
                step: Some(1),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            pass_evs.clone(),
        );
        let env_fail = seed_run(
            &store,
            "ef_01",
            4,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "bind_collision".to_string(),
                message: "Address already in use".to_string(),
                step: Some(1),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            pass_evs.clone(),
        );
        let harness_err = seed_run(
            &store,
            "he_01",
            5,
            RunStatus::HarnessError,
            Some(FailureInfo {
                kind: "missing_agent_jar".to_string(),
                message: "missing jar".to_string(),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
            pass_evs.clone(),
        );
        let mut not_reached = seed_run(
            &store,
            "tnr_01",
            6,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "no tests collected".to_string(),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
            pass_evs,
        );
        not_reached.target_reached = Some(false);
        store
            .write_run_record(&store.root().join(&not_reached.run_id), &not_reached)
            .unwrap();

        let report = cluster_runs(
            &store,
            &[
                target_pass,
                target_fail,
                instr_abort,
                env_fail,
                harness_err,
                not_reached,
            ],
            &BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(report.total_runs, 6);
        assert_eq!(report.passing_runs, 1);
        assert_eq!(report.failing_runs, 1);
        assert_eq!(report.harness_errors, 1);
        assert_eq!(report.distinct_bugs, 1);
        assert_eq!(report.clusters.len(), 1);
        assert_eq!(report.clusters[0].run_ids, vec!["tf_01".to_string()]);
        assert_eq!(report.outcome_breakdown.target_pass, 1);
        assert_eq!(report.outcome_breakdown.target_failure, 1);
        assert_eq!(report.outcome_breakdown.instrumentation_abort, 1);
        assert_eq!(report.outcome_breakdown.environment_failure, 1);
        assert_eq!(report.outcome_breakdown.harness_error, 1);
        assert_eq!(report.outcome_breakdown.target_not_reached, 1);
        assert!(report.summary.contains("4 non-target runs excluded"));
        let ab = report
            .ordering_predicates
            .iter()
            .find(|p| p.site_a == "SiteA.java:10" && p.site_b == "SiteB.java:20")
            .unwrap();
        assert_eq!(ab.a_before_b_pass, 1);
        assert_eq!(ab.a_before_b_fail, 0);
        assert_eq!(ab.b_before_a_pass, 0);
        assert_eq!(ab.b_before_a_fail, 1);
    }

    #[test]
    fn compute_failure_cluster_key_handles_bulky_tail_and_fallback_frames() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let mut bulky_events = Vec::new();
        for step in 1..=12000u64 {
            bulky_events.push(make_ev(
                step,
                "T1",
                EventKind::MemRead,
                "Noise.java:10",
                "x",
            ));
        }
        bulky_events.push(make_ev(12001, "T1", EventKind::Step, "Bug.java:42", "fail"));

        let fail_without_frames = FailureInfo {
            kind: "assertion_error".to_string(),
            message: "expected 1 got 2".to_string(),
            step: Some(12001),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        };

        let r1 = seed_run(
            &store,
            "bulky_01",
            1,
            RunStatus::Fail,
            Some(fail_without_frames.clone()),
            bulky_events.clone(),
        );
        let r2 = seed_run(
            &store,
            "bulky_02",
            2,
            RunStatus::Fail,
            Some(fail_without_frames),
            bulky_events,
        );

        let r1_dir = store.resolve_run(&r1.run_id).unwrap().1;
        let r1_len = fs::metadata(r1_dir.join("events.jsonl")).unwrap().len();
        assert!(r1_len > BULKY_EVENTS_SIZE_BYTES);

        let key1 = compute_failure_cluster_key(&store, &r1, None);
        assert_eq!(key1.0, "assertion_error");
        assert_eq!(key1.1, vec!["Bug.java".to_string(), "Noise.java".to_string()]);

        // Simulate pruned duplicate with `.cluster_frames.json` fallback.
        let r2_dir = store.resolve_run(&r2.run_id).unwrap().1;
        fs::write(
            r2_dir.join(".cluster_frames.json"),
            serde_json::to_vec(&key1.1).unwrap(),
        )
        .unwrap();
        fs::remove_file(r2_dir.join("events.jsonl")).unwrap();

        let key2 = compute_failure_cluster_key(&store, &r2, None);
        assert_eq!(key1, key2);

        let report = cluster_runs(&store, &[r1, r2], &BTreeMap::new()).unwrap();
        assert_eq!(report.distinct_bugs, 1);
        assert_eq!(report.clusters[0].count, 2);
    }

    #[test]
    fn cluster_runs_separates_synthetic_perturbation_failures_from_original_races() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let evs = vec![
            make_ev(1, "T0", EventKind::Step, "Svc.java:10", "x"),
            make_ev(2, "T1", EventKind::Step, "Svc.java:20", "x"),
        ];

        // Original race failure matching expected signature
        let mut orig1 = seed_run(
            &store,
            "orig_01",
            1,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "AssertionError: bad state\nat Svc.run(Svc.java:20)".to_string(),
                step: Some(2),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            evs.clone(),
        );
        orig1.signature_matched = Some(true);

        // Synthetic perturbation failure with identical exception/frames but perturbation_induced=true
        let mut pert1 = seed_run(
            &store,
            "pert_01",
            2,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "AssertionError: bad state\nat Svc.run(Svc.java:20)".to_string(),
                step: Some(2),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            evs.clone(),
        );
        pert1.perturbation_induced = Some(true);
        pert1.perturbation_kind = Some("timeout_chaos".to_string());
        pert1.signature_matched = Some(false);

        // Second synthetic perturbation failure with a different perturbation_kind
        let mut pert2 = seed_run(
            &store,
            "pert_02",
            3,
            RunStatus::Timeout,
            Some(FailureInfo {
                kind: "timeout".to_string(),
                message: "never woke up".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            evs,
        );
        pert2.perturbation_induced = Some(true);
        pert2.perturbation_kind = Some("sleep_sweep:never".to_string());
        pert2.signature_matched = Some(false);

        let report = cluster_runs(&store, &[orig1, pert1, pert2], &BTreeMap::new()).unwrap();
        assert_eq!(report.failing_runs, 3);
        assert_eq!(report.distinct_bugs, 3);
        assert_eq!(report.perturbation_induced_failures, 2);
        assert_eq!(report.original_race_failures, 1);
        assert_eq!(report.signature_matched_runs, 1);
        assert_eq!(report.unmatched_failures, 2);
        assert!(report
            .summary
            .contains("(2 synthetic perturbation-induced, 1 original-race)"));

        let orig_cluster = report
            .clusters
            .iter()
            .find(|c| c.run_ids == vec!["orig_01".to_string()])
            .unwrap();
        assert!(!orig_cluster.perturbation_induced);
        assert_eq!(orig_cluster.perturbation_kind, None);
        assert_eq!(orig_cluster.signature_matched, Some(true));

        let pert1_cluster = report
            .clusters
            .iter()
            .find(|c| c.run_ids == vec!["pert_01".to_string()])
            .unwrap();
        assert!(pert1_cluster.perturbation_induced);
        assert_eq!(
            pert1_cluster.perturbation_kind.as_deref(),
            Some("timeout_chaos")
        );
        assert_eq!(pert1_cluster.signature_matched, Some(false));
    }
}
