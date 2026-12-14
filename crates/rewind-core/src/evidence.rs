//! Shared evidence rules for counterfactual proofs and schedule searches.
//!
//! - [`evidence_eligibility`]: whether a run may serve as a passing or failing twin (one gate for
//!   `prove`, the deciding-step search in `analysis`, and the exhaustive coverage certificate).
//!   It applies the role on top of [`crate::schema::evidence_eligibility`], the single shared
//!   "does this run count as evidence" rule.
//! - [`FailureFingerprint`] / [`failure_identity_matches`]: whether two failing runs are the same
//!   failure (status, failure kind, exception type, stable site), tolerant of the numbers in a
//!   message that vary between twins of the same bug.
//! - [`read_decision_receipt`]: which thread a run actually scheduled at a decision step, read
//!   from its own `schedule.bin` (a forced-choice request is not evidence; the receipt is).

use crate::schedule::{DecisionKind, Schedule};
use crate::schema::{
    classify_outcome, evidence_eligibility as shared_evidence_eligibility,
    is_schedule_verdict_failure, EvidenceIneligible, FailureInfo, OutcomeClass, RunRecord, RunStatus,
};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::Path;

/// The role a run plays in a counterfactual twin pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EvidenceRole {
    /// The run must be a valid, complete target pass.
    PassingTwin,
    /// The run must be a valid target failure (a scheduler verdict abort echo is accepted).
    FailingTwin,
}

/// Why a run cannot serve in the requested [`EvidenceRole`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Ineligibility {
    /// The outcome class is not the one the role needs (`TargetPass` / `TargetFailure`).
    WrongOutcome(OutcomeClass),
    /// `target_reached == Some(false)`.
    TargetNotReached,
    /// `target_entry == Some(false)`.
    TargetNotEntered,
    /// `replayable == Some(false)`.
    NotReplayable,
    /// Unmanaged threads were observed (count).
    UnmanagedThreads(u64),
    /// `valid_completion == Some(false)` (and, for a failure, not a scheduler-abort echo).
    IncompleteExecution,
    /// A `first_blocker` (and, for a failure, not a scheduler-abort echo).
    Blocker,
    /// Passing evidence has zero recorded events or no non-empty trace hash.
    EmptyTrace,
}

impl Ineligibility {
    /// Stable `snake_case` reason code.
    pub fn as_str(self) -> &'static str {
        match self {
            Ineligibility::WrongOutcome(_) => "wrong_outcome",
            Ineligibility::TargetNotReached => "target_not_reached",
            Ineligibility::TargetNotEntered => "target_not_entered",
            Ineligibility::NotReplayable => "not_replayable",
            Ineligibility::UnmanagedThreads(_) => "unmanaged_threads",
            Ineligibility::IncompleteExecution => "incomplete_execution",
            Ineligibility::Blocker => "blocker",
            Ineligibility::EmptyTrace => "empty_trace",
        }
    }
}

impl fmt::Display for Ineligibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `rec` may serve as evidence in `role`. Checks, in order: the outcome class matches the
/// role; `target_reached` / `target_entry` not `Some(false)`; replayable; no unmanaged threads;
/// then (pass) `exit_code == 0`, `failure.is_none()`, non-empty trace/hash,
/// `valid_completion != Some(false)` and no blocker, or (failure) the same unless
/// [`crate::schema::is_schedule_verdict_failure`] identifies the scheduler-abort echo. `None`
/// (unreported) is acceptable everywhere; only an explicit `false` disqualifies.
pub fn evidence_eligibility(rec: &RunRecord, role: EvidenceRole) -> Result<(), Ineligibility> {
    let class = classify_outcome(rec);
    let wanted = match role {
        EvidenceRole::PassingTwin => OutcomeClass::TargetPass,
        EvidenceRole::FailingTwin => OutcomeClass::TargetFailure,
    };
    if class != wanted {
        return Err(Ineligibility::WrongOutcome(class));
    }
    match shared_evidence_eligibility(rec) {
        Ok(_) => {
            if role == EvidenceRole::PassingTwin {
                if rec.exit_code != 0 || rec.failure.is_some() {
                    return Err(Ineligibility::IncompleteExecution);
                }
                if rec.event_count == 0 || !has_non_empty_trace_hash(&rec.event_hash) {
                    return Err(Ineligibility::EmptyTrace);
                }
            }
            Ok(())
        }
        Err(reason) => Err(match reason {
            EvidenceIneligible::TargetNotReached => Ineligibility::TargetNotReached,
            EvidenceIneligible::TargetNotEntered => Ineligibility::TargetNotEntered,
            EvidenceIneligible::NotReplayable => Ineligibility::NotReplayable,
            EvidenceIneligible::UnmanagedThreads => {
                Ineligibility::UnmanagedThreads(rec.unmanaged_threads_observed.unwrap_or(0))
            }
            EvidenceIneligible::InvalidCompletion => Ineligibility::IncompleteExecution,
            EvidenceIneligible::SetupBlocker => Ineligibility::Blocker,
            // Class-level reasons cannot occur once the class matched the role; report the class.
            _ => Ineligibility::WrongOutcome(class),
        }),
    }
}

/// `true` when [`evidence_eligibility`] accepts `rec` in `role`.
pub fn is_evidence_eligible(rec: &RunRecord, role: EvidenceRole) -> bool {
    evidence_eligibility(rec, role).is_ok()
}

/// Stable identity of a failure: status, failure kind, exception type and site. Message text
/// beyond the exception type is deliberately ignored (numbers differ between twins of one bug).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct FailureFingerprint {
    pub status: RunStatus,
    /// `failure.kind`, trimmed and lowercased (`""` without failure info).
    pub kind: String,
    /// Leading dotted identifier of `failure.message` before the first `:` (e.g. `AssertionError`).
    pub exception_type: Option<String>,
    /// `file:line:function` of `failure.location`, or the sorted deadlock resource set.
    pub site: Option<String>,
    /// `site` without the line number.
    pub site_no_line: Option<String>,
}

impl FailureFingerprint {
    /// Fingerprint of a failing run; `None` when `rec` passed.
    pub fn of(rec: &RunRecord) -> Option<Self> {
        Self::from_parts(rec.status, rec.failure.as_ref())
    }

    /// Fingerprint from a status and optional failure info (e.g. a `TwinRunSummary`).
    pub fn from_parts(status: RunStatus, failure: Option<&FailureInfo>) -> Option<Self> {
        if status.is_pass() {
            return None;
        }
        let kind = failure
            .map(|f| f.kind.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let exception_type = failure.and_then(|f| exception_type_of(&f.message));
        let (site, site_no_line) = match failure.map(site_of) {
            Some((s, n)) => (s, n),
            None => (None, None),
        };
        Some(Self {
            status,
            kind,
            exception_type,
            site,
            site_no_line,
        })
    }

    /// Same status, kind, exception type and site.
    pub fn matches(&self, other: &Self) -> bool {
        self.status == other.status
            && self.kind == other.kind
            && self.exception_type == other.exception_type
            && self.site == other.site
    }

    /// Like [`Self::matches`] but compares the site without its line number (for verification
    /// after a source edit shifted lines).
    pub fn matches_ignoring_lines(&self, other: &Self) -> bool {
        self.status == other.status
            && self.kind == other.kind
            && self.exception_type == other.exception_type
            && self.site_no_line == other.site_no_line
    }

    /// Short human-readable description for explanations.
    pub fn describe(&self) -> String {
        let mut out = self.status.to_string();
        if !self.kind.is_empty() {
            out.push('/');
            out.push_str(&self.kind);
        }
        if let Some(ex) = &self.exception_type {
            out.push(' ');
            out.push_str(ex);
        }
        if let Some(site) = &self.site {
            out.push_str(" at ");
            out.push_str(site);
        }
        out
    }
}

/// `true` when both runs failed and their [`FailureFingerprint`]s match.
pub fn failure_identity_matches(original: &RunRecord, candidate: &RunRecord) -> bool {
    match (FailureFingerprint::of(original), FailureFingerprint::of(candidate)) {
        (Some(a), Some(b)) => a.matches(&b),
        _ => false,
    }
}

/// `true` when `event_hash` is non-empty and not the SHA-256 of an empty trace (`compute_event_hash(b"")`).
pub fn has_non_empty_trace_hash(event_hash: &str) -> bool {
    let trimmed = event_hash.trim();
    !trimmed.is_empty() && trimmed != crate::events::compute_event_hash(b"")
}

/// Strict replay-equivalence + evidence-eligibility check between an expected run record and an
/// actual re-executed/fresh run record.
///
/// Rejects divergence/error/harness_error/unmanaged/invalid-timeout statuses, ineligible evidence
/// (`target_reached=false`, `target_entry=false`, `valid_completion=false`, blockers,
/// `replayable=false`, `unmanaged_threads_observed > 0`, wall timeouts, step-budget stops),
/// missing or empty-trace hashes (`compute_event_hash(b"")`), hash mismatches, and mismatched
/// failure fingerprints.
pub fn replay_equivalence_mismatch(expected: &RunRecord, actual: &RunRecord) -> Option<String> {
    if actual.status == RunStatus::Divergence {
        let why = actual
            .failure
            .as_ref()
            .map(|f| f.message.as_str())
            .unwrap_or("replay divergence");
        return Some(format!("the replay diverged ({why})"));
    }
    if actual.status != expected.status {
        return Some(format!(
            "the replay ended with status {} instead of {}",
            actual.status, expected.status
        ));
    }
    if matches!(
        actual.status,
        RunStatus::Divergence
            | RunStatus::Error
            | RunStatus::HarnessError
            | RunStatus::UnmanagedError
    ) {
        return Some(format!(
            "the run ended with invalid status {}",
            actual.status
        ));
    }
    if (expected.status.is_pass() && (expected.exit_code != 0 || expected.failure.is_some()))
        || (actual.status.is_pass() && (actual.exit_code != 0 || actual.failure.is_some()))
    {
        return Some("a passing run carried a non-zero exit code or failure payload".to_string());
    }
    let role = if expected.status.is_pass() {
        EvidenceRole::PassingTwin
    } else {
        EvidenceRole::FailingTwin
    };
    if let Err(why) = evidence_eligibility(expected, role) {
        return Some(format!("the original run is not evidence-eligible ({why})"));
    }
    if let Err(why) = evidence_eligibility(actual, role) {
        return Some(format!("the replay is not evidence-eligible ({why})"));
    }
    if expected.status == RunStatus::Timeout
        && (!is_schedule_verdict_failure(expected) || !is_schedule_verdict_failure(actual))
    {
        return Some(
            "the timeout run is not a valid virtual-clock schedule verdict failure".to_string(),
        );
    }
    if !has_non_empty_trace_hash(&expected.event_hash) {
        return Some("the original run has no recorded trace (empty event hash)".to_string());
    }
    if !has_non_empty_trace_hash(&actual.event_hash) {
        return Some("the replay has no recorded trace (empty event hash)".to_string());
    }
    if actual.event_hash != expected.event_hash {
        return Some(format!(
            "the replay's event hash {:?} differs from the original's {:?}",
            actual.event_hash, expected.event_hash
        ));
    }
    let same_failure = match (
        FailureFingerprint::of(expected),
        FailureFingerprint::of(actual),
    ) {
        (None, None) => true,
        (Some(a), Some(b)) => a.matches(&b),
        _ => false,
    };
    if !same_failure {
        return Some("the replay failed with a different failure identity".to_string());
    }
    None
}

/// `true` iff [`replay_equivalence_mismatch`] returns `None`.
pub fn is_replay_equivalent(expected: &RunRecord, actual: &RunRecord) -> bool {
    replay_equivalence_mismatch(expected, actual).is_none()
}

/// Strict stored-twin summary equivalence check enforcing `evidence_eligibility`, non-empty trace
/// hash (rejecting `compute_event_hash(b"")`), matching status/hash, and matching
/// [`FailureFingerprint`].
pub fn replay_summary_matches(
    expected_status: RunStatus,
    expected_event_hash: &str,
    expected_failure: Option<&FailureInfo>,
    expected_role: EvidenceRole,
    actual: &RunRecord,
) -> bool {
    if matches!(
        expected_status,
        RunStatus::Divergence
            | RunStatus::Error
            | RunStatus::HarnessError
            | RunStatus::UnmanagedError
    ) {
        return false;
    }
    if expected_status.is_pass() && expected_failure.is_some() {
        return false;
    }
    if actual.status.is_pass() && (actual.exit_code != 0 || actual.failure.is_some()) {
        return false;
    }
    if actual.status != expected_status || !is_evidence_eligible(actual, expected_role) {
        return false;
    }
    if actual.status == RunStatus::Timeout && !is_schedule_verdict_failure(actual) {
        return false;
    }
    if !has_non_empty_trace_hash(expected_event_hash)
        || !has_non_empty_trace_hash(&actual.event_hash)
        || actual.event_hash != expected_event_hash
    {
        return false;
    }
    match (
        FailureFingerprint::from_parts(expected_status, expected_failure),
        FailureFingerprint::of(actual),
    ) {
        (None, None) => true,
        (Some(a), Some(b)) => a.matches(&b),
        _ => false,
    }
}

fn exception_type_of(message: &str) -> Option<String> {
    let head = message.split(':').next().unwrap_or("").trim();
    let mut chars = head.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.') {
        return None;
    }
    Some(head.to_string())
}

fn site_of(failure: &FailureInfo) -> (Option<String>, Option<String>) {
    if let Some(loc) = &failure.location {
        let func = loc.function.as_deref().unwrap_or("");
        let line = loc.line.map(|l| l.to_string()).unwrap_or_default();
        return (
            Some(format!("{}:{line}:{func}", loc.file)),
            Some(format!("{}::{func}", loc.file)),
        );
    }
    if let Some(dl) = &failure.deadlock {
        let mut resources: Vec<String> = dl
            .cycle
            .iter()
            .flat_map(|e| e.holds.iter().chain(std::iter::once(&e.waits_for)))
            .map(|r| scrub_identity_hashes(r.trim()))
            .filter(|r| !r.is_empty())
            .collect();
        resources.sort();
        resources.dedup();
        let site = format!("deadlock[{}]", resources.join(","));
        return (Some(site.clone()), Some(site));
    }
    (None, None)
}

/// Replaces `@<hex>` identity hashes with `@...` (same rule as the agent's blocker scrubbing).
fn scrub_identity_hashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '@' && chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
            while chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
                chars.next();
            }
            out.push_str("...");
        }
    }
    out
}

/// What a run actually scheduled at decision step `step`, read from its own `schedule.bin`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecisionReceipt {
    pub step: u64,
    /// `schedule.steps[step - 1].thread_id`: the thread actually scheduled at decision `step`.
    pub observed_tid: u32,
    /// Hex SHA-256 over records `[0, step - 1)` (the decisions before `step`).
    pub prefix_digest: String,
    /// Number of records in the schedule.
    pub schedule_len: usize,
}

/// Reads the decision receipt for `step` from `run_dir/schedule.bin`. `Ok(None)` when
/// `step == 0`, the file is missing, or it has fewer than `step` records; `Err` only when the
/// file exists but cannot be decoded.
pub fn read_decision_receipt(run_dir: &Path, step: u64) -> Result<Option<DecisionReceipt>> {
    if step == 0 {
        return Ok(None);
    }
    let path = run_dir.join("schedule.bin");
    if !path.is_file() {
        return Ok(None);
    }
    let sched = Schedule::read_from_file(&path)?;
    let Ok(idx) = usize::try_from(step - 1) else {
        return Ok(None);
    };
    let Some(record) = sched.steps.get(idx) else {
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    for s in &sched.steps[..idx] {
        hasher.update(s.thread_id.to_le_bytes());
        hasher.update([s.kind as u8]);
        let advance = match s.kind {
            DecisionKind::ClockJump => s.clock_advance_ns.unwrap_or(0),
            _ => 0,
        };
        hasher.update(advance.to_le_bytes());
    }
    Ok(Some(DecisionReceipt {
        step,
        observed_tid: record.thread_id,
        prefix_digest: hex::encode(hasher.finalize()),
        schedule_len: sched.steps.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::ScheduleStep;
    use crate::schema::{BlockerInfo, DeadlockEdge, DeadlockInfo, LocationInfo};
    use tempfile::tempdir;

    fn record(status: &str) -> RunRecord {
        let json = format!(
            r#"{{"formatVersion":1,"runId":"r1","runtime":"python","runtimeVersion":"3.13.0",
            "target":"tests/test_x.py::test_race","command":["python"],"inputsHash":"sha256:00",
            "strategy":"pct","seed":7,"depth":3,"maxSteps":1000,"timeoutVirtualNs":1000000000,
            "status":"{status}","exitCode":0,"steps":12,"virtualTimeNs":0,"eventCount":12,
            "eventHash":"sha256:aa","failure":null,"startedAtUtc":"2026-12-13T00:00:00Z","durationMs":1}}"#
        );
        serde_json::from_str(&json).unwrap()
    }

    fn failing(kind: &str, message: &str, location: Option<LocationInfo>) -> RunRecord {
        let mut rec = record("fail");
        rec.failure = Some(FailureInfo {
            kind: kind.into(),
            message: message.into(),
            step: Some(12),
            thread: Some("T1".into()),
            location,
            deadlock: None,
            divergence: None,
        });
        rec
    }

    fn loc(file: &str, line: u32, function: &str) -> Option<LocationInfo> {
        Some(LocationInfo {
            file: file.into(),
            line: Some(line),
            function: Some(function.into()),
        })
    }

    fn deadlock_record(message: &str) -> RunRecord {
        let mut rec = record("deadlock");
        rec.failure = Some(FailureInfo {
            kind: "deadlock".into(),
            message: message.into(),
            step: Some(12),
            thread: Some("T1".into()),
            location: None,
            deadlock: Some(DeadlockInfo {
                cycle: vec![
                    DeadlockEdge {
                        thread: "T1".into(),
                        holds: vec!["java.lang.Object@1a2b".into()],
                        waits_for: "java.lang.Object@3c4d".into(),
                    },
                    DeadlockEdge {
                        thread: "T2".into(),
                        holds: vec!["java.lang.Object@3c4d".into()],
                        waits_for: "java.lang.Object@1a2b".into(),
                    },
                ],
            }),
            divergence: None,
        });
        rec.valid_completion = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "target".into(),
            class_name: None,
            exception_type: Some("dev.rewind.rt.RewindAbortError".into()),
            message: message.into(),
            stack_top: None,
        });
        rec
    }

    #[test]
    fn evidence_pass_unreported_fields_are_eligible() {
        let rec = record("pass");
        assert_eq!(evidence_eligibility(&rec, EvidenceRole::PassingTwin), Ok(()));
        assert_eq!(
            evidence_eligibility(&rec, EvidenceRole::FailingTwin),
            Err(Ineligibility::WrongOutcome(OutcomeClass::TargetPass))
        );
    }

    #[test]
    fn evidence_pass_with_valid_completion_false_is_rejected() {
        let mut rec = record("pass");
        rec.valid_completion = Some(false);
        assert!(!is_evidence_eligible(&rec, EvidenceRole::PassingTwin));
    }

    #[test]
    fn evidence_pass_with_blocker_is_rejected() {
        let mut rec = record("pass");
        rec.first_blocker = Some(BlockerInfo {
            phase: "before_each".into(),
            class_name: None,
            exception_type: Some("java.lang.IllegalStateException".into()),
            message: "pool closed".into(),
            stack_top: None,
        });
        assert_eq!(
            evidence_eligibility(&rec, EvidenceRole::PassingTwin),
            Err(Ineligibility::Blocker)
        );
    }

    #[test]
    fn evidence_rejects_unreached_unentered_unreplayable_and_unmanaged() {
        let mut rec = record("pass");
        rec.target_reached = Some(false);
        assert!(!is_evidence_eligible(&rec, EvidenceRole::PassingTwin));

        let mut rec = failing("assertion", "AssertionError: x", None);
        rec.target_entry = Some(false);
        assert!(!is_evidence_eligible(&rec, EvidenceRole::FailingTwin));

        let mut rec = failing("assertion", "AssertionError: x", None);
        rec.replayable = Some(false);
        assert_eq!(
            evidence_eligibility(&rec, EvidenceRole::FailingTwin),
            Err(Ineligibility::NotReplayable)
        );

        let mut rec = record("pass");
        rec.unmanaged_threads_observed = Some(2);
        assert_eq!(
            evidence_eligibility(&rec, EvidenceRole::PassingTwin),
            Err(Ineligibility::UnmanagedThreads(2))
        );
        assert_eq!(Ineligibility::UnmanagedThreads(2).to_string(), "unmanaged_threads");
    }

    #[test]
    fn evidence_deadlock_abort_echo_is_eligible_failing_twin() {
        let rec = deadlock_record("deadlock detected: T1 -> T2");
        assert_eq!(evidence_eligibility(&rec, EvidenceRole::FailingTwin), Ok(()));

        let mut rec = failing("assertion", "AssertionError: x", None);
        rec.valid_completion = Some(false);
        assert_eq!(
            evidence_eligibility(&rec, EvidenceRole::FailingTwin),
            Err(Ineligibility::IncompleteExecution)
        );
    }

    #[test]
    fn fingerprint_assertion_and_deadlock_differ() {
        let assertion = failing("assertion", "AssertionError: lost update", loc("t.py", 34, "main"));
        let deadlock = deadlock_record("deadlock detected");
        assert!(!failure_identity_matches(&assertion, &deadlock));
        let fp = FailureFingerprint::of(&deadlock).unwrap();
        assert_eq!(
            fp.site.as_deref(),
            Some("deadlock[java.lang.Object@...]")
        );
        assert!(FailureFingerprint::of(&record("pass")).is_none());
        assert!(!failure_identity_matches(&assertion, &record("pass")));
    }

    #[test]
    fn fingerprint_same_assertion_with_different_numbers_matches() {
        let a = failing(
            "assertion",
            "org.opentest4j.AssertionFailedError: lost update ... expected: <20> but was: <10>",
            loc("AssertionFailureBuilder.java", 151, "org.junit.jupiter.api.AssertionFailureBuilder.build"),
        );
        let b = failing(
            "Assertion",
            "org.opentest4j.AssertionFailedError: lost update ... expected: <20> but was: <13>",
            loc("AssertionFailureBuilder.java", 151, "org.junit.jupiter.api.AssertionFailureBuilder.build"),
        );
        assert!(failure_identity_matches(&a, &b));
        let fp = FailureFingerprint::of(&a).unwrap();
        assert_eq!(fp.exception_type.as_deref(), Some("org.opentest4j.AssertionFailedError"));
        assert!(fp.describe().contains("AssertionFailedError"));

        // Another exception type at the same site is a different failure.
        let c = failing(
            "assertion",
            "java.lang.IllegalStateException: closed",
            loc("AssertionFailureBuilder.java", 151, "org.junit.jupiter.api.AssertionFailureBuilder.build"),
        );
        assert!(!failure_identity_matches(&a, &c));
        // Free-text messages carry no exception type.
        assert_eq!(exception_type_of("assert 7 == 10"), None);
        assert_eq!(exception_type_of("AssertionError"), Some("AssertionError".into()));
    }

    #[test]
    fn fingerprint_line_shift_matches_only_ignoring_lines() {
        let a = failing("assertion", "AssertionError: Lost update: expected 10, got 7", loc("tests/t.py", 34, "main"));
        let b = failing("assertion", "AssertionError: Lost update: expected 10, got 8", loc("tests/t.py", 36, "main"));
        let fa = FailureFingerprint::of(&a).unwrap();
        let fb = FailureFingerprint::of(&b).unwrap();
        assert!(!fa.matches(&fb));
        assert!(fa.matches_ignoring_lines(&fb));
        let c = failing("assertion", "AssertionError: x", loc("tests/other.py", 34, "main"));
        assert!(!fa.matches_ignoring_lines(&FailureFingerprint::of(&c).unwrap()));
    }

    #[test]
    fn receipt_reads_observed_tid_and_prefix_digest() {
        let tmp = tempdir().unwrap();
        let run = |tids: &[u32]| {
            Schedule::new(
                7,
                tids.iter()
                    .map(|&t| ScheduleStep { thread_id: t, kind: DecisionKind::Run, clock_advance_ns: None })
                    .collect(),
            )
        };
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        run(&[0, 0, 1, 0]).write_to_file(&a.join("schedule.bin")).unwrap();
        run(&[0, 0, 0, 1]).write_to_file(&b.join("schedule.bin")).unwrap();

        let ra = read_decision_receipt(&a, 3).unwrap().unwrap();
        let rb = read_decision_receipt(&b, 3).unwrap().unwrap();
        assert_eq!(ra.observed_tid, 1);
        assert_eq!(rb.observed_tid, 0);
        assert_eq!(ra.schedule_len, 4);
        assert_eq!(ra.prefix_digest, rb.prefix_digest);
        assert_ne!(
            read_decision_receipt(&a, 4).unwrap().unwrap().prefix_digest,
            read_decision_receipt(&b, 4).unwrap().unwrap().prefix_digest
        );

        assert_eq!(read_decision_receipt(&a, 0).unwrap(), None);
        assert_eq!(read_decision_receipt(&a, 5).unwrap(), None);
        assert_eq!(read_decision_receipt(&tmp.path().join("missing"), 1).unwrap(), None);
        std::fs::write(a.join("schedule.bin"), b"garbage").unwrap();
        assert!(read_decision_receipt(&a, 1).is_err());
    }

    #[test]
    fn strict_replay_equivalence_rejects_empty_trace_ineligible_timeout_and_fingerprint_drift() {
        let empty_trace = crate::events::compute_event_hash(b"");

        let p_pass = record("pass");
        let a_pass = record("pass");
        assert!(is_replay_equivalent(&p_pass, &a_pass));

        // Empty trace hash compute_event_hash(b"") rejected on both sides.
        let mut p_empty_hash = record("pass");
        p_empty_hash.event_hash = empty_trace.clone();
        let mut a_empty_hash = record("pass");
        a_empty_hash.event_hash = empty_trace;
        assert!(!is_replay_equivalent(&p_empty_hash, &a_empty_hash));

        // UnmanagedError / HarnessError / Divergence rejected even with identical hashes.
        for bad in [
            RunStatus::UnmanagedError,
            RunStatus::HarnessError,
            RunStatus::Divergence,
            RunStatus::Error,
        ] {
            let mut e = record("pass");
            e.status = bad;
            let mut a = record("pass");
            a.status = bad;
            assert!(!is_replay_equivalent(&e, &a), "must reject {bad}");
        }

        // Wall timeout and bare Timeout without virtual-clock verdict rejected.
        let mut wt_a = record("timeout");
        wt_a.failure = Some(FailureInfo {
            kind: "wall_timeout".into(),
            message: "exceeded 1000ms".into(),
            step: Some(12),
            thread: Some("T0".into()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        assert!(!is_replay_equivalent(&wt_a, &wt_a));
        let bare_to = record("timeout");
        assert!(!is_replay_equivalent(&bare_to, &bare_to));

        // Virtual-clock schedule verdict timeout is accepted when eligible & matching.
        let mut vt = record("timeout");
        vt.failure = Some(FailureInfo {
            kind: "timeout".into(),
            message: "virtual timeout exceeded (1000000ns)".into(),
            step: Some(12),
            thread: Some("T0".into()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        assert!(is_replay_equivalent(&vt, &vt));

        // Ineligible pass (target_reached=false, unmanaged threads > 0) rejected.
        let mut unreached = record("pass");
        unreached.target_reached = Some(false);
        assert!(!is_replay_equivalent(&unreached, &unreached));
        let mut unmanaged = record("pass");
        unmanaged.unmanaged_threads_observed = Some(1);
        assert!(!is_replay_equivalent(&unmanaged, &unmanaged));

        // FailureFingerprint mismatch rejected even when status + event_hash match.
        let f1 = failing("assertion", "AssertionError: a", loc("a.py", 10, "f1"));
        let f2 = failing("assertion", "ValueError: b", loc("a.py", 10, "f1"));
        assert!(!is_replay_equivalent(&f1, &f2));
        assert!(is_replay_equivalent(&f1, &f1));

        assert!(replay_summary_matches(
            f1.status,
            &f1.event_hash,
            f1.failure.as_ref(),
            EvidenceRole::FailingTwin,
            &f1,
        ));
        assert!(!replay_summary_matches(
            f1.status,
            &f1.event_hash,
            f1.failure.as_ref(),
            EvidenceRole::FailingTwin,
            &f2,
        ));

        // Contradictory PassingTwin checks: non-zero exitCode, failure payload, event_count==0,
        // or empty trace hash must all be rejected for PassingTwin and replay_summary_matches.
        let mut p_empty_count = record("pass");
        p_empty_count.event_count = 0;
        assert_eq!(
            evidence_eligibility(&p_empty_count, EvidenceRole::PassingTwin),
            Err(Ineligibility::EmptyTrace)
        );
        let mut p_empty_hash = record("pass");
        p_empty_hash.event_hash = crate::events::compute_event_hash(b"");
        assert_eq!(
            evidence_eligibility(&p_empty_hash, EvidenceRole::PassingTwin),
            Err(Ineligibility::EmptyTrace)
        );
        let mut p_bad_exit = record("pass");
        p_bad_exit.exit_code = 1;
        assert!(!is_evidence_eligible(&p_bad_exit, EvidenceRole::PassingTwin));
        assert!(!replay_summary_matches(
            RunStatus::Pass,
            &p_pass.event_hash,
            Some(&f1.failure.as_ref().unwrap().clone()),
            EvidenceRole::PassingTwin,
            &p_pass,
        ));
    }
}
