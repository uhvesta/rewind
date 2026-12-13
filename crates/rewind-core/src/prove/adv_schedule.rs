//! Adversarial tests for schedule-proof acceptance (F-PROOF-01/02/03): a PROVEN_CAUSAL verdict
//! must rest on an executed, eligible negative control with the original failure identity, on
//! decision receipts that show the forced choice was actually taken, and on non-empty events.

use super::tests::{make_event, write_mock_run};
use super::*;
use crate::runner::WorkerCommand;
use crate::schedule::ScheduleStep;
use tempfile::tempdir;

/// Python mock worker modelling a real one: the pivot is decision step 3, where T0 (chosen in
/// the original run) and T1 are both runnable. Fresh runs and forks write `events.jsonl`,
/// `schedule.bin` (record `k-1` = the thread actually scheduled at decision `k`, prefix
/// included) and the worker result; a replay reproduces its parent byte for byte. `scenario` is
/// Python run for non-replay modes that may set `sched_t1` (T1 scheduled at decision 3),
/// `status`, `failure`, `write_events` and `jvm` (the chosen thread's first event is at `k+1`).
struct AdvAdapter {
    scenario: &'static str,
}

const PRELUDE: &str = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
fs = cfg.get("forcedStep")
ft = cfg.get("forcedTid")
seed = int(cfg["seed"])
depth = int(cfg["depth"])
ASSERTION = {"kind": "assertion", "message": "race lost", "step": 4}

def ev(step, tid, kind, op, loc, res):
    return {"step": step, "t": step * 1000, "tid": tid, "kind": kind, "op": op, "loc": loc, "res": res, "detail": ""}

def write_result(res):
    for name in ("mock_result.json", ".worker_result.json"):
        with open(os.path.join(run_dir, name), "w") as out:
            json.dump(res, out)

if mode == "replay":
    parent_events = cfg.get("parentEventsPath")
    parent = os.path.dirname(parent_events or cfg.get("parentSchedulePath"))
    if parent_events and os.path.isfile(parent_events):
        with open(parent_events) as pf:
            text = pf.read()
        with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
            out.write(text)
    with open(os.path.join(parent, "mock_result.json")) as rf:
        write_result(json.load(rf))
    sys.exit(0)

sched_t1 = mode == "fork" and fs == 3 and ft == 1
status = "fail"
failure = ASSERTION
write_events = True
jvm = False
"#;

const EPILOGUE: &str = r#"
events = [
    ev(0, "T0", "RUN_START", "start", "", ""),
    ev(1, "T0", "THREAD_CREATE", "thread.start", "race.py:5", "T1"),
    ev(2, "T0", "STEP", "prep", "race.py:8", ""),
]
first = 3
if jvm:
    events.append(ev(3, "T0", "STEP", "yield", "race.py:9", ""))
    first = 4
if sched_t1:
    order = [("T1", "MEM_WRITE", "write", "race.py:21"), ("T0", "MEM_READ", "read", "race.py:12")]
else:
    order = [("T0", "MEM_READ", "read", "race.py:12"), ("T1", "MEM_WRITE", "write", "race.py:21")]
for i, (tid, kind, op, loc) in enumerate(order):
    events.append(ev(first + i, tid, kind, op, loc, "shared_x"))
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    if write_events:
        for e in events:
            out.write(json.dumps(e, separators=(",", ":")) + "\n")
tids = [0, 0, 1, 0, 0] if sched_t1 else [0, 0, 0, 1, 0]
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + seed.to_bytes(8, "little")
for t in tids:
    data += bytes([t, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
write_result({"status": status, "exitCode": 0 if status == "pass" else 1, "steps": events[-1]["step"],
              "virtualTimeNs": 4000, "failure": None if status == "pass" else failure})
"#;

/// The forced choice decides: T1 at decision 3 passes, T0 fails. Depth-1 fresh runs pass.
const GENUINE: &str = r#"
status = "pass" if sched_t1 or (mode == "run" and depth == 1) else "fail"
"#;

/// The forced choice is irrelevant: every fork passes because its continuation (derived seed /
/// depth) differs from the original's; only the original configuration fails.
const SUFFIX_ONLY: &str = r#"
status = "pass" if (mode == "fork" or depth == 1) else "fail"
"#;

impl WorkerAdapter for AdvAdapter {
    fn build_command(
        &self,
        _req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<WorkerCommand> {
        let script = format!("{PRELUDE}\n{}\n{EPILOGUE}", self.scenario);
        Ok(WorkerCommand {
            program: "python3".to_string(),
            args: vec!["-c".to_string(), script, config_path.to_string_lossy().into_owned()],
            env: Vec::new(),
            cwd: Some(run_dir.to_path_buf()),
        })
    }
}

/// Writes the original failing run `orig` (T0 at decision 3, assertion "race lost") with a
/// branch-point manifest listing `alternatives` at step 3.
fn seed_original(store: &RunStore, alternatives: &[u32]) -> PathBuf {
    let events = vec![
        make_event(0, "T0", EventKind::RunStart, "start", "", ""),
        make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
        make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
        make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
        make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
    ];
    let step = |t: u32| ScheduleStep { thread_id: t, kind: DecisionKind::Run, clock_advance_ns: None };
    let sched = Schedule::new(7, vec![step(0), step(0), step(0), step(1), step(0)]);
    let dir = write_mock_run(store, "orig", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
    let (mut rec, _) = store.read_run_record("orig").unwrap();
    rec.failure.as_mut().unwrap().message = "race lost".to_string();
    store.write_run_record(&dir, &rec).unwrap();
    fs::write(
        dir.join("mock_result.json"),
        r#"{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{"kind":"assertion","message":"race lost","step":4}}"#,
    )
    .unwrap();
    let alts: Vec<String> = alternatives.iter().map(|a| a.to_string()).collect();
    fs::write(
        dir.join("branch_points.json"),
        format!(
            r#"{{"schemaVersion":"{BRANCH_POINTS_SCHEMA_VERSION}","runId":"orig","totalBranchPoints":1,"truncated":false,"branchPoints":[{{"step":3,"chosenTid":0,"alternatives":[{}],"loc":"race.py:12","op":"read"}}]}}"#,
            alts.join(",")
        ),
    )
    .unwrap();
    dir
}

fn prove(store: &RunStore, scenario: &'static str, max_probes: usize, jobs: Option<usize>) -> CausalProof {
    prove_schedule_causation(
        store,
        &AdvAdapter { scenario },
        "orig",
        &ProveConfig {
            max_probes,
            jobs,
            ..Default::default()
        },
    )
    .unwrap()
}

/// F-PROOF-01 (a): forcing the alternative passes, but forcing the ORIGINAL choice under the same
/// continuation also passes. The switch is not causal; the original run must not stand in for
/// the control. Before: PROVEN_CAUSAL with `failTwin == orig`.
#[test]
fn adv_suffix_only_failure_is_control_passed_not_proven() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[1]);
    let proof = prove(&store, SUFFIX_ONLY, 64, None);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "control_passed", "{}", proof.explanation);
    assert!(proof.fail_twin.is_none());
    assert!(proof.explanation.contains("control_passed"), "{}", proof.explanation);
}

/// F-PROOF-01 (b): a budget that cannot hold candidate + control + 2 replays stops the search
/// honestly; the original run is never used as the fail twin.
#[test]
fn adv_budget_too_small_for_control_is_probe_budget_exhausted() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[1]);
    for jobs in [None, Some(4)] {
        let proof = prove(&store, GENUINE, 3, jobs);
        assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "jobs={jobs:?}: {}", proof.explanation);
        assert_eq!(proof.cause_kind, "probe_budget_exhausted", "jobs={jobs:?}: {}", proof.explanation);
        assert!(proof.fail_twin.as_ref().is_none_or(|t| t.run_id != "orig"));
    }
}

/// F-PROOF-01 (c): with a budget of exactly candidate + control + 2 replays, the first
/// candidate is verifiable both sequentially and in parallel waves (which must not spend the
/// reserved verification budget). Before: jobs=4 spent all 4 probes on candidates.
#[test]
fn adv_jobs1_and_jobs4_agree_under_small_budget() {
    let tmp = tempdir().unwrap();
    let seq_store = RunStore::new(tmp.path().join("seq"));
    let par_store = RunStore::new(tmp.path().join("par"));
    seed_original(&seq_store, &[1]);
    seed_original(&par_store, &[1]);
    let seq = prove(&seq_store, GENUINE, 4, Some(1));
    let par = prove(&par_store, GENUINE, 4, Some(4));
    assert_eq!(seq.verdict, ProofVerdict::ProvenCausal, "{}", seq.explanation);
    assert_eq!(par.verdict, ProofVerdict::ProvenCausal, "{}", par.explanation);
    assert_eq!(seq.pivot, par.pivot);
    assert_eq!(seq.probes_executed, 4);
    assert_eq!(par.probes_executed, 4);
}

/// F-PROOF-01 (d): a genuine single-switch race still proves, with an executed control as the
/// fail twin (never the original run).
#[test]
fn adv_genuine_race_proves_with_executed_control() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[1]);
    let proof = prove(&store, GENUINE, 64, None);
    assert_eq!(proof.verdict, ProofVerdict::ProvenCausal, "{}", proof.explanation);
    let pivot = proof.pivot.as_ref().unwrap();
    assert_eq!((pivot.step, pivot.pass_tid.as_str(), pivot.fail_tid.as_str()), (3, "T1", "T0"));
    let fail_twin = proof.fail_twin.as_ref().unwrap();
    assert_ne!(fail_twin.run_id, "orig");
    assert_ne!(Some(fail_twin.run_id.clone()), proof.original_run_id);
}

/// T9 is never runnable at decision 3: the worker silently ignores the forced tid and schedules
/// T0, yet the forced request passes for an unrelated reason; forcing T0 fails as usual.
const ABSENT_THREAD: &str = r#"
sched_t1 = False
status = "pass" if (mode == "fork" and ft == 9) or (mode == "run" and depth == 1) else "fail"
"#;

/// Genuine race, but forks write an empty `events.jsonl`.
const NO_TWIN_EVENTS: &str = r#"
status = "pass" if sched_t1 or (mode == "run" and depth == 1) else "fail"
write_events = mode != "fork"
"#;

/// Genuine race with JVM-style labels: the event at step 3 is T0's yield; the thread chosen at
/// decision 3 emits its first event at step 4.
const JVM_LABELS: &str = r#"
status = "pass" if sched_t1 or (mode == "run" and depth == 1) else "fail"
jvm = True
"#;

/// F-PROOF-02 (a): a forced thread the worker never scheduled must not be credited. Before:
/// PROVEN_CAUSAL with pivot `T9`.
#[test]
fn adv_absent_forced_thread_is_forced_choice_not_observed() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[9]);
    let proof = prove(&store, ABSENT_THREAD, 64, None);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{:?}", proof.pivot);
    assert_eq!(proof.cause_kind, "forced_choice_not_observed", "{}", proof.explanation);
    assert!(proof.pivot.is_none());
}

/// F-PROOF-02 (b): twins without events cannot establish prefix identity. The runner already
/// turns a fork with an empty trace into a divergence, so no candidate is a PASS; the proof must
/// say the probes were invalid instead of "no flip passed" (it used to credit the depth-1 pass as
/// "1 single-flip probe(s) turned 'orig' into PASS").
#[test]
fn adv_twins_without_events_are_rejected() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[1]);
    let proof = prove(&store, NO_TWIN_EVENTS, 64, None);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
    assert!(proof.pivot.is_none() && proof.pass_twin.is_none());
    assert_eq!(proof.cause_kind, "candidate_probes_invalid", "{}", proof.explanation);
    assert!(proof.explanation.contains("non-target outcome"), "{}", proof.explanation);
    assert!(!proof.explanation.contains("into PASS"), "{}", proof.explanation);
    assert!(proof.outcome_breakdown.invalid_runs() >= 1, "{:?}", proof.outcome_breakdown);
}

/// F-PROOF-02 (c): pivot labels come from the scheduled thread's own first event at/after the
/// decision. Before: the pass label was T0's yield event at step 3 (`race.py:9`).
#[test]
fn adv_pivot_labels_come_from_the_scheduled_thread() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[1]);
    let proof = prove(&store, JVM_LABELS, 64, None);
    assert_eq!(proof.verdict, ProofVerdict::ProvenCausal, "{}", proof.explanation);
    let pivot = proof.pivot.as_ref().unwrap();
    assert_eq!((pivot.pass_tid.as_str(), pivot.pass_loc.as_str(), pivot.pass_op.as_str()), ("T1", "race.py:21", "write"));
    assert_eq!((pivot.fail_tid.as_str(), pivot.fail_loc.as_str(), pivot.fail_op.as_str()), ("T0", "race.py:9", "yield"));
}

/// The control (original choice forced under the candidate's continuation) dies with a deadlock.
const INCIDENTAL_DEADLOCK: &str = r#"
status = "pass" if sched_t1 or (mode == "run" and depth == 1) else "fail"
if mode == "fork" and not sched_t1:
    status = "deadlock"
    failure = {"kind": "deadlock", "message": "deadlock detected: T0 -> T1", "step": 4}
"#;

/// The control dies with another exception at another site.
const INCIDENTAL_EXCEPTION: &str = r#"
status = "pass" if sched_t1 or (mode == "run" and depth == 1) else "fail"
if mode == "fork" and not sched_t1:
    failure = {"kind": "exception", "message": "java.lang.IllegalStateException: pool closed", "step": 4,
               "location": {"file": "Pool.java", "line": 9, "function": "Pool.close"}}
"#;

/// F-PROOF-03 (a): a control that fails with another identity is an incidental failure, never a
/// fail twin. Before: accepted (status classes "match") -> PROVEN_CAUSAL.
#[test]
fn adv_incidental_control_failure_is_not_a_fail_twin() {
    for scenario in [INCIDENTAL_DEADLOCK, INCIDENTAL_EXCEPTION] {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        seed_original(&store, &[1]);
        let proof = prove(&store, scenario, 64, None);
        assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
        assert_eq!(proof.cause_kind, "incidental_failure", "{}", proof.explanation);
        assert!(proof.fail_twin.is_none());
    }
}

/// F-PROOF-03 (b): a supplied signature that does not match the original run refuses the proof
/// before any probe. Before: matching was silently switched off and the proof proceeded.
#[test]
fn adv_expected_signature_missing_original_is_signature_mismatch() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    seed_original(&store, &[1]);
    let proof = prove_schedule_causation(
        &store,
        &AdvAdapter { scenario: GENUINE },
        "orig",
        &ProveConfig {
            expected_signature: Some(ExpectedSignature {
                assertion_contains: vec!["unrelated failure".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "signature_mismatch");
    assert_eq!(proof.signature_matched, Some(false));
    assert_eq!(proof.probes_executed, 0);
}

/// F-PROOF-03 (c): a replay whose trace is empty on both sides proves nothing. Before: the two
/// hashes of the empty trace compared equal -> "identical".
#[test]
fn adv_replay_with_empty_event_hashes_is_not_identical() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    let step = |t: u32| ScheduleStep { thread_id: t, kind: DecisionKind::Run, clock_advance_ns: None };
    let sched = Schedule::new(7, vec![step(0), step(0), step(0), step(1)]);
    let dir = write_mock_run(&store, "empty_twin", RunStatus::Fail, 4, &[], Some(&sched), Some(true));
    fs::write(
        dir.join("mock_result.json"),
        r#"{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{"kind":"assertion","message":"counter mismatch","step":4}}"#,
    )
    .unwrap();
    let (rec, _) = store.read_run_record("empty_twin").unwrap();
    assert_eq!(rec.event_hash, crate::events::compute_event_hash(b""));
    let req = build_request_from_record(&rec, &ProveConfig::default());
    let mut probes = 0usize;
    let identical =
        replay_run_and_verify(&store, &AdvAdapter { scenario: GENUINE }, &rec, &req, &mut probes, None)
            .unwrap();
    assert!(!identical);

    let mut blank = rec.clone();
    blank.event_hash = String::new();
    let identical =
        replay_run_and_verify(&store, &AdvAdapter { scenario: GENUINE }, &blank, &req, &mut probes, None)
            .unwrap();
    assert!(!identical);
}
