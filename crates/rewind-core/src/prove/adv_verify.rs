//! Adversarial tests for `verify_proof` (F-PROOF-05, audits A4:P05 + A6:C15): `rewind prove --verify` must not keep a
//! stale proof, and must not say FIXED for a fix it did not exercise.
//!
//! The worker is a scripted `python3 -c` mock that behaves like a real worker: it writes a faithful `schedule.bin`
//! (record `s-1` = thread scheduled at decision `s`), a complete `branch_points.json` when asked or on failure, honours
//! `mode` run/fork/replay and `forcedStep`/`forcedTid`, and is switched between scenarios through a shared JSON value.

use super::tests::{make_event, write_mock_run};
use super::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tempfile::{tempdir, TempDir};

const WORKER: &str = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
sc = json.loads(os.environ["REWIND_ADV_SCENARIO"])
run_dir = cfg["runDir"]
mode = cfg.get("mode")
D = int(sc["d"])
enabled = [int(t) for t in sc["enabled"]]
default_first = int(sc["default_first"])
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")
forced = forced_step is not None and forced_tid is not None

def write_result(res):
    with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
        json.dump(res, out)

def ev(step, tid, kind, op, loc, res):
    return {"step": step, "t": step * 1000, "tid": "T%d" % tid, "kind": kind, "op": op, "loc": loc, "res": res, "detail": ""}

def emit(events):
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for e in events:
            out.write(json.dumps(e, separators=(",", ":")) + "\n")

harness = sc.get("harness")
if harness == "all" or (harness == "unforced" and mode == "run" and not forced) or (harness == "forked" and mode == "fork"):
    emit([ev(0, 0, "RUN_START", "start", "", "")])
    write_result({"status": "harness_error", "exitCode": 1, "steps": 0, "virtualTimeNs": 0,
                  "failure": {"kind": "agent_error", "message": "agent attach failed"}})
    sys.exit(0)

def read_sched(path):
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError:
        return []
    out = []
    pos = 16
    while pos + 2 <= len(data):
        out.append(data[pos])
        pos += 2
    return out

def parent_choice():
    recs = read_sched(cfg.get("parentSchedulePath") or "")
    return recs[D - 1] if len(recs) >= D else None

def honour(choice):
    if forced and forced_step == D and forced_tid in enabled and not sc.get("ignore_forced"):
        return forced_tid
    return choice

if mode == "replay":
    choice = parent_choice()
elif mode == "fork":
    from_step = int(cfg.get("forkFromStep") or 0)
    if from_step > D:
        choice = parent_choice()
    elif from_step == D:
        pc = parent_choice()
        choice = honour(default_first if pc is None else pc)
    else:
        choice = honour(default_first)
else:
    choice = honour(default_first)
if choice is None or choice not in enabled:
    choice = default_first
second = 1 - choice
reader = int(sc["reader"])

def actor(step, tid):
    if tid == reader:
        return ev(step, tid, "MEM_READ", sc["reader_op"], sc["reader_loc"], sc["res"])
    return ev(step, tid, "MEM_WRITE", sc["writer_op"], sc["writer_loc"], sc["res"])

events = [ev(0, 0, "RUN_START", "start", "", ""), ev(1, 0, "THREAD_CREATE", "thread.start", "race.py:5", "T1")]
for s in range(2, D):
    events.append(ev(s, 0, "STEP", "prep", "race.py:%d" % (6 + s), ""))
events.append(actor(D, choice))
events.append(actor(D + 1, second))
if sc.get("asyncio"):
    # A Python asyncio ready-queue choice among two callbacks (not a thread decision).
    events.append(ev(D + 2, 0, "STEP", "asyncio.ready", "base_events.py:1", "idx=0/2"))
emit(events)

sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
for tid in [0] * (D - 1) + [choice, second]:
    sched += bytes([tid, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(sched)

failing = bool(sc["bug"]) and choice == reader
if cfg.get("recordBranchPoints") or failing:
    points = []
    if len(enabled) > 1:
        yield_ev = events[D - 1]
        points.append({"step": D, "chosenTid": choice, "alternatives": [t for t in enabled if t != choice],
                       "loc": yield_ev["loc"], "op": yield_ev["op"]})
    if sc.get("manifest") != "missing":
        with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
            json.dump({"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"),
                       "totalBranchPoints": len(points), "truncated": False, "branchPoints": points}, out)

if failing:
    write_result({"status": "fail", "exitCode": 1, "steps": D + 1, "virtualTimeNs": (D + 1) * 1000,
                  "failure": {"kind": sc["fail_kind"], "message": sc["fail_message"], "step": D + 1,
                              "location": {"file": sc["fail_file"], "line": int(sc["assert_line"]),
                                           "function": sc["fail_function"]}}})
else:
    write_result({"status": "pass", "exitCode": 0, "steps": D + 1, "virtualTimeNs": (D + 1) * 1000})
"#;

/// Mock worker whose behaviour is the JSON scenario in `scenario` at command-build time.
struct AdvAdapter {
    scenario: Arc<Mutex<Value>>,
}

impl WorkerAdapter for AdvAdapter {
    fn build_command(
        &self,
        _req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<crate::runner::WorkerCommand> {
        let scenario = self.scenario.lock().unwrap().to_string();
        Ok(crate::runner::WorkerCommand {
            program: "python3".to_string(),
            args: vec![
                "-c".to_string(),
                WORKER.to_string(),
                config_path.to_string_lossy().into_owned(),
            ],
            env: vec![("REWIND_ADV_SCENARIO".to_string(), scenario)],
            cwd: Some(run_dir.to_path_buf()),
        })
    }
}

/// Lost update: decision at step 3 between T0 (reader) and T1 (writer); reader first fails.
fn buggy() -> Value {
    json!({
        "d": 3, "reader": 0, "bug": true, "enabled": [0, 1], "default_first": 0,
        "ignore_forced": false, "harness": null, "manifest": "complete",
        "reader_loc": "race.py:12", "reader_op": "read", "writer_loc": "race.py:21", "writer_op": "write",
        "res": "shared_x", "fail_kind": "assertion", "fail_message": "AssertionError: lost update: expected 2, got 1",
        "fail_file": "tests/test_race.py", "fail_function": "test_counter", "assert_line": 30
    })
}

fn with(mut base: Value, patch: Value) -> Value {
    for (k, v) in patch.as_object().unwrap() {
        base[k] = v.clone();
    }
    base
}

struct Fixture {
    _tmp: TempDir,
    store: RunStore,
    scenario: Arc<Mutex<Value>>,
    adapter: AdvAdapter,
    req: RunRequest,
    fail_rec: RunRecord,
    pass_rec: RunRecord,
    proof: CausalProof,
}

impl Fixture {
    fn set(&self, scenario: Value) {
        *self.scenario.lock().unwrap() = scenario;
    }

    fn verify(&self, proof: &CausalProof) -> CausalProof {
        verify_proof(Some(&self.store), Some(&self.adapter), proof, None).unwrap()
    }

    fn delete_recorded_runs(&self) {
        let _ = self.store.delete_run(&self.fail_rec.run_id);
        let _ = self.store.delete_run(&self.pass_rec.run_id);
    }

    fn stored_run_count(&self) -> usize {
        fs::read_dir(self.store.root())
            .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).count())
            .unwrap_or(0)
    }
}

/// A PROVEN_CAUSAL proof built from real mock runs: the unforced run (T0 reads first, fails) and a
/// fork at decision 3 forced to T1 (writer first, passes).
fn schedule_fixture() -> Fixture {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    let scenario = Arc::new(Mutex::new(buggy()));
    let adapter = AdvAdapter {
        scenario: Arc::clone(&scenario),
    };
    write_mock_run(
        &store,
        "adv_template",
        RunStatus::Fail,
        1,
        &[make_event(0, "T0", EventKind::RunStart, "start", "", "")],
        None,
        Some(true),
    );
    let (template, _) = store.read_run_record("adv_template").unwrap();
    let req = build_request_from_record(&template, &ProveConfig::default());
    store.delete_run("adv_template").unwrap();

    let fail_rec = execute_single_run(&store, &adapter, &req).unwrap();
    assert_eq!(fail_rec.status, RunStatus::Fail, "fixture: unforced run must fail");
    let fail_dir = store.root().join(&fail_rec.run_id);
    let pass_req = build_pass_fork_request(&req, &fail_rec, &fail_dir, 3, 1, req.depth);
    let pass_rec = execute_single_run(&store, &adapter, &pass_req).unwrap();
    assert_eq!(pass_rec.status, RunStatus::Pass, "fixture: forced T1 must pass");

    let mut proof = build_inconclusive_proof(
        "single_schedule_switch",
        "At step 3 scheduling T1 (write at race.py:21) instead of T0 (read at race.py:12) switches FAIL to PASS."
            .to_string(),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        4,
    )
    .with_replay_metadata(&req, Some(&fail_rec));
    proof.verdict = ProofVerdict::ProvenCausal;
    proof.common_prefix_steps = 3;
    proof.minimal_diff_size = 1;
    proof.pivot = Some(ProofPivot {
        step: 3,
        pass_tid: "T1".to_string(),
        pass_loc: "race.py:21".to_string(),
        pass_op: "write".to_string(),
        fail_tid: "T0".to_string(),
        fail_loc: "race.py:12".to_string(),
        fail_op: "read".to_string(),
    });
    proof.flipped_order = Some(FlippedOrder {
        first_event: "T0 read shared_x".to_string(),
        second_event: "T1 write shared_x".to_string(),
        shared_resource: "shared_x".to_string(),
    });
    proof.pass_twin = Some(TwinRunSummary::from_record(&pass_rec));
    proof.fail_twin = Some(TwinRunSummary::from_record(&fail_rec));
    proof.necessity_proven = true;
    proof.sufficiency_proven = true;
    proof.verification = ProofVerification {
        pass_replayed_identical: true,
        fail_replayed_identical: true,
        prefix_identical: true,
    };
    Fixture {
        _tmp: tmp,
        store,
        scenario,
        adapter,
        req,
        fail_rec,
        pass_rec,
        proof,
    }
}

fn show(p: &CausalProof) -> String {
    format!(
        "verdict={} causeKind={} probes={} failTwin={:?} passTwin={:?} pivotStep={:?} explanation={}",
        p.verdict,
        p.cause_kind,
        p.probes_executed,
        p.fail_twin.as_ref().map(|t| (&t.run_id, &t.event_hash)),
        p.pass_twin.as_ref().map(|t| (&t.run_id, &t.event_hash)),
        p.pivot.as_ref().map(|pv| pv.step),
        p.explanation
    )
}

/// The bug is still present: the result is a FRESH witness (new twins, verified) or `still_failing` with the fresh
/// failing run - never the input twins presented as re-verified.
fn assert_still_buggy_fresh(out: &CausalProof, old: &CausalProof) {
    let old_fail = old.fail_twin.as_ref().unwrap();
    let old_pass = old.pass_twin.as_ref().unwrap();
    assert_ne!(out.verdict, ProofVerdict::Fixed, "{}", show(out));
    let fail = out.fail_twin.as_ref().unwrap_or_else(|| panic!("no fresh fail twin: {}", show(out)));
    assert_ne!(fail.run_id, old_fail.run_id, "old fail twin returned: {}", show(out));
    assert!(!fail.event_hash.is_empty(), "{}", show(out));
    match out.verdict {
        ProofVerdict::ProvenCausal => {
            let pass = out.pass_twin.as_ref().unwrap();
            assert_ne!(pass.run_id, old_pass.run_id, "old pass twin returned: {}", show(out));
            assert!(out.verification.pass_replayed_identical && out.verification.fail_replayed_identical);
        }
        ProofVerdict::Inconclusive => {
            assert_eq!(out.cause_kind, "still_failing", "{}", show(out));
            assert!(out.pass_twin.is_none(), "{}", show(out));
            assert!(!out.verification.pass_replayed_identical && !out.verification.fail_replayed_identical);
        }
        _ => panic!("unexpected verdict: {}", show(out)),
    }
}

/// (a1) The store holds other runs under the twin ids than the proof recorded (digests differ). Before: the stored runs
/// replayed and the proof came back PROVEN_CAUSAL carrying the stale twin hashes as verified.
#[test]
fn adv_verify_stale_store_twins_are_not_reverified() {
    let fx = schedule_fixture();
    let mut stale = fx.proof.clone();
    stale.pass_twin.as_mut().unwrap().event_hash = "sha256:stale-pass".to_string();
    stale.fail_twin.as_mut().unwrap().event_hash = "sha256:stale-fail".to_string();
    let out = fx.verify(&stale);
    assert_still_buggy_fresh(&out, &stale);
    let fresh_fail = out.fail_twin.as_ref().unwrap();
    assert_ne!(fresh_fail.event_hash, "sha256:stale-fail", "{}", show(&out));
}

/// (a2) Twins deleted, the user's edit shifted the race to decision 5 and the assertion to line 33; the bug is still
/// there. Before: PROVEN_CAUSAL with the OLD twins and only `pivot.step` rewritten to 5.
#[test]
fn adv_verify_shifted_bug_with_twins_deleted_returns_fresh_evidence() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(buggy(), json!({"d": 5, "assert_line": 33})));
    let out = fx.verify(&fx.proof);
    assert_still_buggy_fresh(&out, &fx.proof);
    if out.verdict == ProofVerdict::ProvenCausal {
        assert_eq!(out.pivot.as_ref().unwrap().step, 5, "{}", show(&out));
    }
}

/// (b1) Every run passes, but the pivot line now executes a different operation (the racy read/write never runs).
/// Before: FIXED (anchors matched by loc only, forced checks at an unrelated step passed).
#[test]
fn adv_verify_pivot_site_replaced_is_not_fixed() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(
        buggy(),
        json!({"bug": false, "reader_op": "lock.acquire", "writer_op": "lock.acquire", "res": "lock_l"}),
    ));
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "not_reproduced", "{}", show(&out));
    assert!(out.explanation.contains("0/3"), "{}", show(&out));
}

/// (b2) Every run passes and never reaches the pivot file at all. Before: verification_unexpected_failure.
#[test]
fn adv_verify_pivot_site_never_executed_is_not_reproduced() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(
        buggy(),
        json!({"bug": false, "reader_loc": "other.py:3", "reader_op": "compute",
               "writer_loc": "other.py:4", "writer_op": "compute", "res": "other"}),
    ));
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "not_reproduced", "{}", show(&out));
}

/// (c) Writer-first is the default and the worker ignores forcedTid, so the reader-first order (the bug, still
/// present) is never scheduled. Before: FIXED.
#[test]
fn adv_verify_ignored_forced_choice_is_not_fixed() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(buggy(), json!({"default_first": 1, "ignore_forced": true})));
    let out = fx.verify(&fx.proof);
    assert_ne!(out.verdict, ProofVerdict::Fixed, "{}", show(&out));
    assert_eq!(out.cause_kind, "not_reproduced", "{}", show(&out));
    assert!(out.explanation.contains("not observed"), "{}", show(&out));
}

/// (d1) The fresh unforced runs are harness errors. Before: verification_unexpected_failure (the forced probes were
/// counted clean first).
#[test]
fn adv_verify_harness_error_in_fresh_runs_is_unexpected_failure() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(buggy(), json!({"bug": false, "harness": "unforced"})));
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "verification_unexpected_failure", "{}", show(&out));
    assert!(out.explanation.contains("harness"), "{}", show(&out));
}

/// (d2) Every forced (fork) run is a harness error; the alternative order is never exercised. Before: FIXED.
#[test]
fn adv_verify_harness_error_in_forced_runs_is_not_fixed() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(buggy(), json!({"bug": false, "harness": "forked"})));
    let out = fx.verify(&fx.proof);
    assert_ne!(out.verdict, ProofVerdict::Fixed, "{}", show(&out));
    assert_eq!(out.cause_kind, "not_reproduced", "{}", show(&out));
}

/// (e) The edit renumbered the threads (reader is now T1), the writer-first order is the default, and the bug is still
/// present. The old pivot TIDs denote other roles. Before: verification_unexpected_failure (not a fresh witness).
#[test]
fn adv_verify_tid_drift_with_bug_present_is_not_fixed() {
    let fx = schedule_fixture();
    fx.delete_recorded_runs();
    fx.set(with(buggy(), json!({"reader": 1})));
    let out = fx.verify(&fx.proof);
    assert_still_buggy_fresh(&out, &fx.proof);
}

/// (f1) Genuine fix: both orders at the pivot decision pass with confirmed receipts. Passing probes are cleaned up.
#[test]
fn adv_verify_genuine_fix_with_both_orders_exercised_is_fixed() {
    let fx = schedule_fixture();
    let before_runs = fx.stored_run_count();
    fx.set(with(buggy(), json!({"bug": false})));
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::Fixed, "{}", show(&out));
    assert!(out.explanation.contains("confirmed decision receipts"), "{}", show(&out));
    assert!(out.probes_executed >= 9, "{}", show(&out));
    assert_eq!(fx.stored_run_count(), before_runs, "transient passing probes must be deleted");
}

/// (f2) Lock fix: the writer can no longer run at the pivot site (complete manifest, no branch point) -> FIXED via
/// `excluded`. With the manifest missing the same runs are NOT enough.
#[test]
fn adv_verify_lock_fix_excluded_alternative_is_fixed_only_with_complete_manifest() {
    let fx = schedule_fixture();
    fx.set(with(buggy(), json!({"bug": false, "enabled": [0]})));
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::Fixed, "{}", show(&out));
    assert!(out.explanation.contains("had no alternative thread enabled"), "{}", show(&out));

    fx.set(with(buggy(), json!({"bug": false, "enabled": [0], "manifest": "missing"})));
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "not_reproduced", "{}", show(&out));
}

/// (g) A FIXED proof re-executes (and goes back to a bug verdict when the bug returns); a never-proven INCONCLUSIVE and
/// an evidence-less FIXED file give `verification_skipped` without executing. Before: returned unchanged.
#[test]
fn adv_verify_reverifies_fixed_and_skips_never_proven() {
    let fx = schedule_fixture();
    fx.set(with(buggy(), json!({"bug": false})));
    let mut fixed = fx.verify(&fx.proof);
    assert_eq!(fixed.verdict, ProofVerdict::Fixed, "{}", show(&fixed));
    fixed.probes_executed = 0;

    let again = fx.verify(&fixed);
    assert_eq!(again.verdict, ProofVerdict::Fixed, "{}", show(&again));
    assert!(again.probes_executed > 0, "FIXED must re-execute: {}", show(&again));

    // Regression: the bug is back.
    fx.set(buggy());
    let regressed = fx.verify(&fixed);
    assert_ne!(regressed.verdict, ProofVerdict::Fixed, "{}", show(&regressed));
    assert!(regressed.probes_executed > 0, "{}", show(&regressed));

    let never = build_inconclusive_proof(
        "no_single_switch_witness",
        "nothing".to_string(),
        Some(fx.fail_rec.run_id.clone()),
        Some(fx.fail_rec.target.clone()),
        Some(7),
        12,
    );
    let out = fx.verify(&never);
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "verification_skipped", "{}", show(&out));
    assert_eq!(out.probes_executed, 0, "{}", show(&out));
    assert!(out.explanation.contains("nothing was executed"), "{}", show(&out));

    let mut empty_fixed = never;
    empty_fixed.verdict = ProofVerdict::Fixed;
    empty_fixed.cause_kind = "fixed".to_string();
    let out = verify_proof(None, None, &empty_fixed, None).unwrap();
    assert_eq!(out.cause_kind, "verification_skipped", "{}", show(&out));
    assert_eq!(out.probes_executed, 0);

    // A never-proven proof that carries a failing twin stays never-proven: neither the cause kind `prove` itself
    // reports for an unverified search (`incidental_failure`) nor a previous `verification_skipped` result may be
    // re-executed as a deterministic proof (whose depth-1 runs pass for any race, which would read as FIXED).
    for cause in ["incidental_failure", "verification_skipped"] {
        let mut unproven = empty_fixed.clone();
        unproven.verdict = ProofVerdict::Inconclusive;
        unproven.cause_kind = cause.to_string();
        unproven.fail_twin = Some(TwinRunSummary::from_record(&fx.fail_rec));
        fx.set(with(buggy(), json!({"bug": false})));
        let out = fx.verify(&unproven);
        assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{cause}: {}", show(&out));
        assert_eq!(out.cause_kind, "verification_skipped", "{cause}: {}", show(&out));
        assert_eq!(out.probes_executed, 0, "{cause}: {}", show(&out));
    }
}

/// The fixture's evidence re-labelled as a deterministic proof (no pivot, no pass twin).
fn deterministic_proof(fx: &Fixture) -> CausalProof {
    let mut det = fx.proof.clone();
    det.verdict = ProofVerdict::ProvenDeterministic;
    det.cause_kind = "deterministic_bug".to_string();
    det.pivot = None;
    det.flipped_order = None;
    det.pass_twin = None;
    det
}

/// (h) Deterministic proof: the fresh depth-1 run fails with a DIFFERENT failure. Before: PROVEN_DETERMINISTIC kept
/// (old twin). A matching failure stays PROVEN_DETERMINISTIC with the FRESH run as fail twin, provided the fresh run
/// is certified schedule-independent (complete manifest, zero decisions: `enabled: [0]`).
#[test]
fn adv_verify_deterministic_proof_with_different_failure_is_unexpected() {
    let fx = schedule_fixture();
    let det = deterministic_proof(&fx);

    fx.set(with(
        buggy(),
        json!({"fail_kind": "exception", "fail_message": "ValueError: unexpected state",
               "fail_function": "helper", "assert_line": 50}),
    ));
    let out = fx.verify(&det);
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "verification_unexpected_failure", "{}", show(&out));

    fx.set(with(buggy(), json!({"enabled": [0]})));
    let out = fx.verify(&det);
    assert_eq!(out.verdict, ProofVerdict::ProvenDeterministic, "{}", show(&out));
    let fresh = out.fail_twin.as_ref().unwrap();
    assert_ne!(fresh.run_id, fx.fail_rec.run_id, "{}", show(&out));
    assert!(out.verification.fail_replayed_identical, "{}", show(&out));
    let _ = &fx.req;
}

/// Deterministic proof, current code still fails at depth 1 but the fresh run records 1 decision point (two threads
/// enabled at decision 3). Before: PROVEN_DETERMINISTIC re-asserted from one serial order. After: still_failing.
#[test]
fn adv_verify_deterministic_still_failing_with_decision_is_not_reproven() {
    let fx = schedule_fixture();
    fx.set(buggy());
    let out = fx.verify(&deterministic_proof(&fx));
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "still_failing", "{}", show(&out));
    assert!(out.explanation.contains("1 decision point(s)"), "{}", show(&out));
    assert!(!out.necessity_proven && !out.sufficiency_proven, "{}", show(&out));
    let fresh = out.fail_twin.as_ref().unwrap();
    assert_ne!(fresh.run_id, fx.fail_rec.run_id, "{}", show(&out));
}

/// Same failure, zero decision points, but an asyncio ready-queue choice (`idx=0/2`) in the trace. Before:
/// PROVEN_DETERMINISTIC. After: still_failing (the ready-queue order is a schedule choice).
#[test]
fn adv_verify_deterministic_still_failing_with_asyncio_choice_is_not_reproven() {
    let fx = schedule_fixture();
    fx.set(with(buggy(), json!({"enabled": [0], "asyncio": true})));
    let out = fx.verify(&deterministic_proof(&fx));
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "still_failing", "{}", show(&out));
    assert!(out.explanation.contains("asyncio"), "{}", show(&out));
}

/// Current code passes at depth 1 on 3 seeds but the run has 1 decision point whose other order was never run.
/// Before: FIXED. After: not_reproduced.
#[test]
fn adv_verify_deterministic_passes_with_decision_is_not_fixed() {
    let fx = schedule_fixture();
    fx.set(with(buggy(), json!({"bug": false})));
    let out = fx.verify(&deterministic_proof(&fx));
    assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{}", show(&out));
    assert_eq!(out.cause_kind, "not_reproduced", "{}", show(&out));
    assert_eq!(out.probes_executed, 3, "all 3 seeds run: {}", show(&out));
    assert!(out.explanation.contains("1 decision point(s)"), "{}", show(&out));
}

/// Current code passes at depth 1 and the complete manifest has zero decisions -> FIXED (non-regression).
#[test]
fn adv_verify_deterministic_passes_with_zero_decision_certificate_is_fixed() {
    let fx = schedule_fixture();
    fx.set(with(buggy(), json!({"bug": false, "enabled": [0]})));
    let out = fx.verify(&deterministic_proof(&fx));
    assert_eq!(out.verdict, ProofVerdict::Fixed, "{}", show(&out));
    assert_eq!(out.probes_executed, 1, "{}", show(&out));
}

/// The exact path is still used when nothing changed: the recorded twins replay identically -> PROVEN_CAUSAL.
#[test]
fn adv_verify_unchanged_code_keeps_proven_causal_via_exact_replay() {
    let fx = schedule_fixture();
    let out = fx.verify(&fx.proof);
    assert_eq!(out.verdict, ProofVerdict::ProvenCausal, "{}", show(&out));
    assert_eq!(out.fail_twin, fx.proof.fail_twin, "{}", show(&out));
    assert!(out.verification.pass_replayed_identical && out.verification.fail_replayed_identical);
    assert_eq!(out.probes_executed, 2, "{}", show(&out));
}
