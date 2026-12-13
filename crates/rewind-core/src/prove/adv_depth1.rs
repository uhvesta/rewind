//! Adversarial tests for the depth-1 "deterministic" verdict (F-PROOF-04) and for branch-point
//! provenance and probe accounting (F-PROOF-10). PROVEN_DETERMINISTIC needs a certificate that
//! exactly one schedule exists (a complete decision manifest with no decision between two or more
//! runnable threads, and no asyncio ready-queue choice); a failure that merely reproduces at depth
//! 1 is INCONCLUSIVE `reproduced_at_depth_1`.

use super::tests::{make_event, write_mock_run};
use super::*;
use crate::runner::WorkerCommand;
use crate::schedule::ScheduleStep;
use tempfile::tempdir;

/// Python mock worker modelling a real one. Race model: T0 starts T1 (step 1) and yields at step
/// 2, where T0 and T1 are both runnable (one branch point). T0 writing first (A-then-B) fails,
/// T1 first (forced with `forcedStep=2, forcedTid=1`) passes; unforced runs, including the depth-1
/// run, pick T0. `schedule.bin` records the thread scheduled at each decision. A decision manifest
/// is written when requested or on failure, shaped by `manifest`. A replay reproduces its parent
/// byte for byte (events and result), unless `replay_failure` says otherwise. Every launch is
/// appended to `LOG`.
struct D1Adapter {
    scenario: &'static str,
    log: PathBuf,
}

const HEAD: &str = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
fs = cfg.get("forcedStep")
ft = cfg.get("forcedTid")
seed = int(cfg["seed"])
depth = int(cfg["depth"])
record_bp = bool(cfg.get("recordBranchPoints"))
with open(LOG, "a") as lf:
    lf.write(mode + " depth=" + str(depth) + "\n")

# Scenario knobs.
single_thread = False
manifest = "complete"   # complete | missing | truncated
asyncio_choice = False
replay_failure = None
"#;

const BODY: &str = r#"
def ev(step, tid, kind, op, loc, res):
    return {"step": step, "t": step * 1000, "tid": tid, "kind": kind, "op": op, "loc": loc, "res": res, "detail": ""}

def write_result(res):
    for name in ("mock_result.json", ".worker_result.json"):
        with open(os.path.join(run_dir, name), "w") as out:
            json.dump(res, out)

def race_points(t1_first):
    return [{"step": 2, "chosenTid": 1 if t1_first else 0, "alternatives": [0 if t1_first else 1],
             "loc": "r.py:3", "op": "ready"}]

def write_manifest(points):
    if manifest == "missing":
        return
    truncated = manifest == "truncated"
    with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
        json.dump({"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"),
                   "totalBranchPoints": len(points) + (1 if truncated else 0), "truncated": truncated,
                   "branchPoints": points}, out)

if mode == "replay":
    parent_events = cfg["parentEventsPath"]
    parent = os.path.dirname(parent_events)
    with open(parent_events) as pf:
        text = pf.read()
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        out.write(text)
    with open(os.path.join(parent, "mock_result.json")) as rf:
        res = json.load(rf)
    if replay_failure is not None and res.get("failure") is not None:
        res["failure"] = replay_failure
    if record_bp:
        write_manifest([] if single_thread else race_points(False))
    write_result(res)
    sys.exit(0)

if single_thread:
    events = [ev(0, "T0", "RUN_START", "start", "", ""), ev(1, "T0", "STEP", "compute", "det.py:4", "")]
    sched = [0]
    if asyncio_choice:
        # pick_asyncio_ready_index: a choice among 2 ready callbacks is a schedule decision.
        events.append(ev(2, "T0", "STEP", "asyncio.ready", "det.py:7", "idx=0/2"))
        sched.append(0)
    points = []
    passed = False
else:
    t1_first = mode == "fork" and fs == 2 and ft == 1
    events = [
        ev(0, "T0", "RUN_START", "start", "", ""),
        ev(1, "T0", "THREAD_CREATE", "thread.start", "r.py:2", "T1"),
        ev(2, "T0", "STEP", "ready", "r.py:3", ""),
    ]
    order = [("T1", "r.py:9"), ("T0", "r.py:4")] if t1_first else [("T0", "r.py:4"), ("T1", "r.py:9")]
    for i, (tid, loc) in enumerate(order):
        events.append(ev(3 + i, tid, "MEM_WRITE", "write", loc, "x"))
    sched = [0, 1, 0, 0] if t1_first else [0, 0, 1, 0]
    points = race_points(t1_first)
    passed = t1_first

with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + seed.to_bytes(8, "little")
for t in sched:
    data += bytes([t, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
last = events[-1]["step"]
if record_bp or not passed:
    write_manifest(points)
write_result({"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": last,
              "virtualTimeNs": last * 1000,
              "failure": None if passed else {"kind": "assertion", "message": "race lost", "step": last}})
"#;

impl WorkerAdapter for D1Adapter {
    fn build_command(
        &self,
        _req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<WorkerCommand> {
        let script = format!(
            "LOG = {:?}\n{HEAD}\n{}\n{BODY}",
            self.log.to_string_lossy(),
            self.scenario
        );
        Ok(WorkerCommand {
            program: "python3".to_string(),
            args: vec!["-c".to_string(), script, config_path.to_string_lossy().into_owned()],
            env: Vec::new(),
            cwd: Some(run_dir.to_path_buf()),
        })
    }
}

/// The two-thread race above.
const RACE: &str = "";
/// One thread, always fails; the worker writes a complete, empty manifest.
const SINGLE: &str = "single_thread = True";
const SINGLE_NO_MANIFEST: &str = "single_thread = True\nmanifest = \"missing\"";
const SINGLE_TRUNCATED: &str = "single_thread = True\nmanifest = \"truncated\"";
const SINGLE_ASYNCIO: &str = "single_thread = True\nasyncio_choice = True";
/// The race, but a replay reports another failure (exception at another site) than its parent.
const RACE_REPLAY_OTHER_FAILURE: &str = r#"
replay_failure = {"kind": "exception", "message": "java.lang.IllegalStateException: pool closed", "step": 4,
                  "location": {"file": "Pool.java", "line": 9, "function": "Pool.close"}}
"#;

/// The original run's decision manifest: complete and listing no candidate (so the single-switch
/// search has nothing to probe and step 4 is reached).
const ORIG_NO_CANDIDATES: &str = r#"{"schemaVersion":"rewind-branch-points/v1","runId":"orig","totalBranchPoints":0,"truncated":false,"branchPoints":[]}"#;
/// The original run's complete decision manifest for the race (one branch point at step 2).
const ORIG_RACE_MANIFEST: &str = r#"{"schemaVersion":"rewind-branch-points/v1","runId":"orig","totalBranchPoints":1,"truncated":false,"branchPoints":[{"step":2,"chosenTid":0,"alternatives":[1],"loc":"r.py:3","op":"ready"}]}"#;

struct Case {
    _tmp: tempfile::TempDir,
    store: RunStore,
    adapter: D1Adapter,
}

/// The original failing run `orig` (seed 7) as the mock worker writes it unforced, plus `manifest`
/// as its `branch_points.json` when given.
fn case(scenario: &'static str, single_thread: bool, manifest: Option<&str>) -> Case {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    let mut events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
    let tids: Vec<u32> = if single_thread {
        events.push(make_event(1, "T0", EventKind::Step, "compute", "det.py:4", ""));
        vec![0]
    } else {
        events.push(make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "r.py:2", "T1"));
        events.push(make_event(2, "T0", EventKind::Step, "ready", "r.py:3", ""));
        events.push(make_event(3, "T0", EventKind::MemWrite, "write", "r.py:4", "x"));
        events.push(make_event(4, "T1", EventKind::MemWrite, "write", "r.py:9", "x"));
        vec![0, 0, 1, 0]
    };
    let steps = events.last().map_or(0, |e| e.step);
    let sched = Schedule::new(
        7,
        tids.iter()
            .map(|&t| ScheduleStep { thread_id: t, kind: DecisionKind::Run, clock_advance_ns: None })
            .collect(),
    );
    let dir = write_mock_run(&store, "orig", RunStatus::Fail, steps, &events, Some(&sched), Some(true));
    let (mut rec, _) = store.read_run_record("orig").unwrap();
    rec.failure.as_mut().unwrap().message = "race lost".to_string();
    store.write_run_record(&dir, &rec).unwrap();
    fs::write(
        dir.join("mock_result.json"),
        format!(
            r#"{{"status":"fail","exitCode":1,"steps":{steps},"virtualTimeNs":{},"failure":{{"kind":"assertion","message":"race lost","step":{steps}}}}}"#,
            steps * 1000
        ),
    )
    .unwrap();
    if let Some(m) = manifest {
        fs::write(dir.join("branch_points.json"), m).unwrap();
    }
    let log = tmp.path().join("launches.log");
    Case { _tmp: tmp, store, adapter: D1Adapter { scenario, log } }
}

fn prove(c: &Case, max_probes: usize) -> CausalProof {
    prove_schedule_causation(
        &c.store,
        &c.adapter,
        "orig",
        &ProveConfig {
            max_probes,
            ..Default::default()
        },
    )
    .unwrap()
}

/// Worker launches so far (every mode).
fn launches(c: &Case) -> usize {
    fs::read_to_string(&c.adapter.log).map_or(0, |s| s.lines().count())
}

/// The depth-1 run must be the kept fail twin, not the original.
fn assert_depth1_fail_twin(c: &Case, proof: &CausalProof) {
    let twin = proof.fail_twin.as_ref().expect("depth-1 run is the fail twin");
    assert_ne!(twin.run_id, "orig");
    let (rec, _) = c.store.read_run_record(&twin.run_id).expect("depth-1 fail twin is kept");
    assert_eq!(rec.depth, 1);
}

fn assert_reproduced_at_depth_1(c: &Case, proof: &CausalProof) {
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "reproduced_at_depth_1", "{}", proof.explanation);
    assert!(!proof.necessity_proven && !proof.sufficiency_proven);
    assert!(proof.pass_twin.is_none() && proof.pivot.is_none());
    assert_depth1_fail_twin(c, proof);
    assert!(
        proof.explanation.contains("schedule-independence is not certified"),
        "{}",
        proof.explanation
    );
}

/// Serial-order race: at the single decision (T0, T1 runnable) T0-then-T1 fails and T1-then-T0
/// passes; no preemption is needed, and the depth-1 run with the original seed picks T0 first.
/// Its complete manifest lists that 1 decision.
/// Before (predicted from reading the old code, not measured): PROVEN_DETERMINISTIC
/// `deterministic_bug`, necessity = sufficiency = true. After: INCONCLUSIVE
/// `reproduced_at_depth_1`, both flags false, the depth-1 run as fail twin, 1 decision measured.
#[test]
fn adv_depth1_serial_order_race_is_not_deterministic() {
    let c = case(RACE, false, Some(ORIG_NO_CANDIDATES));
    let proof = prove(&c, 64);
    assert_reproduced_at_depth_1(&c, &proof);
    assert!(
        proof.explanation.contains("decision points with two or more runnable threads: 1;"),
        "{}",
        proof.explanation
    );
}

/// Single thread, always fails, complete empty manifest: exactly one schedule exists.
/// Before and after: PROVEN_DETERMINISTIC (after: with the depth-1 run as fail twin).
#[test]
fn adv_depth1_single_thread_failure_with_empty_complete_manifest_is_deterministic() {
    let c = case(SINGLE, true, Some(ORIG_NO_CANDIDATES));
    let proof = prove(&c, 64);
    assert_eq!(proof.verdict, ProofVerdict::ProvenDeterministic, "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "deterministic_bug");
    assert!(proof.necessity_proven && proof.sufficiency_proven);
    assert!(proof.verification.fail_replayed_identical);
    assert_depth1_fail_twin(&c, &proof);
    assert_eq!(proof.probes_executed, 2, "depth-1 run + its cold replay");
}

/// Same always-failing worker, but the depth-1 run's manifest is (a) missing or (b) truncated,
/// so the number of decisions is unknown.
/// Before (predicted from reading the old code, not measured): PROVEN_DETERMINISTIC for both.
/// After: INCONCLUSIVE `reproduced_at_depth_1` with "unknown" decisions in the explanation.
#[test]
fn adv_depth1_missing_or_truncated_manifest_is_not_deterministic() {
    for (scenario, why) in [
        (SINGLE_NO_MANIFEST, "unknown: no decision manifest was written"),
        (SINGLE_TRUNCATED, "unknown: decision manifest truncated"),
    ] {
        let c = case(scenario, true, Some(ORIG_NO_CANDIDATES));
        let proof = prove(&c, 64);
        assert_reproduced_at_depth_1(&c, &proof);
        assert!(proof.explanation.contains(why), "{why}: {}", proof.explanation);
    }
}

/// Complete empty manifest, but the trace holds an asyncio ready-queue choice among 2 callbacks
/// (`op=asyncio.ready`, `res=idx=0/2`), which the thread manifest does not list.
/// Before (predicted from reading the old code, not measured): PROVEN_DETERMINISTIC.
/// After: INCONCLUSIVE `reproduced_at_depth_1`, the asyncio choice counted.
#[test]
fn adv_depth1_asyncio_ready_choice_is_not_deterministic() {
    let c = case(SINGLE_ASYNCIO, true, Some(ORIG_NO_CANDIDATES));
    let proof = prove(&c, 64);
    assert_reproduced_at_depth_1(&c, &proof);
    assert!(
        proof
            .explanation
            .contains("asyncio ready-queue choices among two or more callbacks: 1"),
        "{}",
        proof.explanation
    );
}

/// `max_probes = 1` leaves exactly one probe at step 4 (nothing to probe in step 3): the depth-1
/// run and its replay do not fit, so the run must not be launched.
/// Before (predicted from reading the old code, not measured): the depth-1 run was launched (1
/// worker launch, 1 probe) and its replay refused by the budget. After: 0 launches, 0 probes.
#[test]
fn adv_depth1_not_run_without_budget_for_replay() {
    let c = case(SINGLE, true, Some(ORIG_NO_CANDIDATES));
    let proof = prove(&c, 1);
    assert_eq!(launches(&c), 0, "no worker may be launched");
    assert_eq!(proof.probes_executed, 0);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
    assert_ne!(proof.cause_kind, "reproduced_at_depth_1");
}

/// The original run has no manifest, so a recording replay supplies the branch points. That
/// replay ends with the same status but another failure identity (an exception at another
/// site), so it is not a re-execution of the original and its points describe another run.
/// Before (predicted from reading the old code, not measured): its points were used (status was
/// not `divergence`) and the search went on, ending PROVEN_CAUSAL at step 2. After: INCONCLUSIVE
/// `non_deterministic_replay` after that single replay.
#[test]
fn adv_recording_replay_with_different_failure_is_non_deterministic_replay() {
    let c = case(RACE_REPLAY_OTHER_FAILURE, false, None);
    let proof = prove(&c, 64);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive, "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "non_deterministic_replay", "{}", proof.explanation);
    assert!(proof.explanation.contains("different failure identity"), "{}", proof.explanation);
    assert_eq!(proof.probes_executed, 1);
    assert_eq!(launches(&c), 1);
    assert_eq!(proof.outcome_breakdown.total_runs(), 2, "{:?}", proof.outcome_breakdown);
}

/// Every executed run, cold replays included, enters the outcome breakdown exactly once:
/// total = 1 (original) + probes executed.
/// Before (predicted from reading the old code, not measured): replays were missing, e.g. a
/// PROVEN_CAUSAL race proof (candidate + control + 2 replays) totalled 3 instead of 5 and the
/// deterministic proof (depth-1 run + replay) 2 instead of 3. After: equal.
#[test]
fn adv_replays_are_counted_in_outcome_breakdown() {
    let causal = case(RACE, false, Some(ORIG_RACE_MANIFEST));
    let proof = prove(&causal, 64);
    assert_eq!(proof.verdict, ProofVerdict::ProvenCausal, "{}", proof.explanation);
    assert_eq!(proof.probes_executed, 4);
    assert_eq!(launches(&causal), proof.probes_executed);
    assert_eq!(proof.outcome_breakdown.total_runs(), 1 + proof.probes_executed, "{:?}", proof.outcome_breakdown);

    for (scenario, single_thread) in [(SINGLE, true), (RACE, false)] {
        let c = case(scenario, single_thread, Some(ORIG_NO_CANDIDATES));
        let proof = prove(&c, 64);
        assert_eq!(launches(&c), proof.probes_executed, "{}", proof.explanation);
        assert_eq!(
            proof.outcome_breakdown.total_runs(),
            1 + proof.probes_executed,
            "{}: {:?}",
            proof.cause_kind,
            proof.outcome_breakdown
        );
    }
}
