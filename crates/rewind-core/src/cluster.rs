//! Failure clustering by normalized stack signature and ordering-predicate correlation.

use crate::schema::{CanonicalEvent, EventKind, FailureInfo, RunRecord};
use crate::store::RunStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

const MAX_TOP_FRAMES: usize = 3;
const MAX_SITES_PER_RUN: usize = 256;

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

/// Complete clustering and ordering-predicate correlation report.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterReport {
    pub summary: String,
    pub total_runs: usize,
    pub passing_runs: usize,
    pub failing_runs: usize,
    pub distinct_bugs: usize,
    pub clusters: Vec<FailureCluster>,
    pub ordering_predicates: Vec<OrderingPredicateScore>,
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
        let is_pass = rec.status.is_pass();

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

    type ClusterKey = (String, Vec<String>, String);
    let mut grouped: BTreeMap<ClusterKey, (Vec<String>, String)> = BTreeMap::new();

    for rec in records {
        if rec.status.is_pass() {
            passing_runs += 1;
            continue;
        }
        failing_runs += 1;

        let events = load_run_events_if_present(store, &rec.run_id);
        let exception_type =
            extract_exception_type(rec.failure.as_ref(), &rec.status.to_string());
        let top_frames = extract_top_frames(rec.failure.as_ref(), events.as_deref());
        let deciding_loc = deciding_locs
            .get(&rec.run_id)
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

        let sample_msg = rec
            .failure
            .as_ref()
            .map(|f| f.message.clone())
            .unwrap_or_default();

        let key = (exception_type, top_frames, deciding_loc);
        let entry = grouped.entry(key).or_insert_with(|| (Vec::new(), sample_msg));
        entry.0.push(rec.run_id.clone());
    }

    let mut raw_clusters: Vec<(ClusterKey, Vec<String>, String)> = grouped
        .into_iter()
        .map(|(k, (mut run_ids, msg))| {
            run_ids.sort();
            (k, run_ids, msg)
        })
        .collect();

    raw_clusters.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    let clusters: Vec<FailureCluster> = raw_clusters
        .into_iter()
        .enumerate()
        .map(|(idx, ((exc, frames, dec_loc), run_ids, sample_message))| FailureCluster {
            cluster_id: format!("cluster-{}", idx + 1),
            exception_type: exc,
            normalized_top_frames: frames,
            deciding_step_loc: dec_loc,
            count: run_ids.len(),
            run_ids,
            sample_message,
        })
        .collect();

    let distinct_bugs = clusters.len();
    let summary = format!("{distinct_bugs} distinct bugs across {failing_runs} failing seeds");
    let ordering_predicates = compute_ordering_predicates(store, records);

    Ok(ClusterReport {
        summary,
        total_runs: records.len(),
        passing_runs,
        failing_runs,
        distinct_bugs,
        clusters,
        ordering_predicates,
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
}
