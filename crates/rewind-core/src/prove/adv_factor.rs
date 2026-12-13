//! Adversarial tests for single-factor proofs (F-PROOF-11, audit A4:P07): a PROVEN perturbation verdict rests on two
//! contrasts that each differ in the candidate factor alone (FULL re-executed vs FULL minus A, CLEAN vs CLEAN plus A),
//! every run evidence-eligible in its role, every failure the original's failure, and all of them replayed.
//!
//! The worker is a scripted `python3 -c` mock whose outcome is a function of the perturbation flags in its config
//! (`rules`: the first rule whose `when` flags all match decides; no match gives `default`). It ignores `mode`, so a
//! replay reproduces its run exactly. "Before" verdicts in the doc comments are predicted from reading the old code,
//! not measured.

use super::tests::{make_event, write_mock_run};
use super::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::{tempdir, TempDir};

const WORKER: &str = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
sc = json.loads(os.environ["REWIND_ADV_FACTOR"])
run_dir = cfg["runDir"]
outcome = sc["default"]
for rule in sc["rules"]:
    if all(bool(cfg.get(k, False)) == bool(v) for k, v in rule["when"].items()):
        outcome = rule["then"]
        break
failed = outcome["status"] == "fail"
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 1000, "tid": "T0", "kind": "STEP", "op": "read", "loc": "cache.py:9", "res": "", "detail": outcome.get("detail", "ok")},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": outcome["status"], "exitCode": 1 if failed else 0, "steps": 1, "virtualTimeNs": 1000,
               "failure": {"kind": outcome["kind"], "message": outcome["message"], "step": 1} if failed else None}, out)
"#;

/// Mock worker driven by a fixed scenario; counts every launched run (probes and replays).
struct FactorAdapter {
    scenario: String,
    calls: AtomicUsize,
}

impl WorkerAdapter for FactorAdapter {
    fn build_command(
        &self,
        _req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<crate::runner::WorkerCommand> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(crate::runner::WorkerCommand {
            program: "python3".to_string(),
            args: vec![
                "-c".to_string(),
                WORKER.to_string(),
                config_path.to_string_lossy().into_owned(),
            ],
            env: vec![("REWIND_ADV_FACTOR".to_string(), self.scenario.clone())],
            cwd: Some(run_dir.to_path_buf()),
        })
    }
}

/// The original's failure (what `write_mock_run` records): assertion "counter mismatch".
fn bug() -> Value {
    json!({"status": "fail", "kind": "assertion", "message": "counter mismatch", "detail": "stale"})
}

fn pass() -> Value {
    json!({"status": "pass", "detail": "fresh"})
}

fn when(flags: Value, then: Value) -> Value {
    json!({"when": flags, "then": then})
}

struct Fixture {
    _tmp: TempDir,
    store: RunStore,
    adapter: FactorAdapter,
}

impl Fixture {
    /// A stored failing run `orig` (seed 7, assertion "counter mismatch") with `flags` active.
    fn new(rules: Value, default: Value, flags: &[&str]) -> Fixture {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let dir = write_mock_run(&store, "orig", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("orig").unwrap();
        for flag in flags {
            match *flag {
                "gcChaos" => rec.perturbations.gc_chaos = true,
                "staleReads" => rec.perturbations.stale_reads = true,
                other => panic!("unknown flag {other}"),
            }
        }
        store.write_run_record(&dir, &rec).unwrap();
        let scenario = json!({"rules": rules, "default": default}).to_string();
        Fixture {
            _tmp: tmp,
            store,
            adapter: FactorAdapter {
                scenario,
                calls: AtomicUsize::new(0),
            },
        }
    }

    fn prove(&self, max_probes: usize) -> CausalProof {
        prove_perturbation_causation(
            &self.store,
            &self.adapter,
            "orig",
            &ProveConfig {
                max_probes,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn calls(&self) -> usize {
        self.adapter.calls.load(Ordering::SeqCst)
    }

    fn twin(&self, summary: Option<&TwinRunSummary>) -> RunRecord {
        let id = &summary.expect("twin summary").run_id;
        self.store.read_run_record(id).expect("twin run kept").0
    }
}

fn spec_of(rec: &RunRecord) -> ContrastSpec {
    ContrastSpec {
        req: build_request_from_record(rec, &ProveConfig::default()),
        env: Vec::new(),
    }
}

/// A (staleReads) and B (gcChaos) active, the failure needs A only.
/// Before: PROVEN_PERTURBATION_CAUSAL with pass twin = {gcChaos} and fail twin = {staleReads}: the stored twins
/// differ in A and B. After: PROVEN, pass twin = FULL minus A ({gcChaos}), fail twin = FULL re-executed
/// ({gcChaos, staleReads}): one field apart.
#[test]
fn adv_factor_two_active_factors_twins_differ_in_one_field() {
    let fx = Fixture::new(
        json!([when(json!({"staleReads": true}), bug())]),
        pass(),
        &["gcChaos", "staleReads"],
    );
    let proof = fx.prove(64);
    assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal, "{}", proof.explanation);
    assert_eq!(proof.factor.as_ref().unwrap().name, "staleReads");
    assert_eq!(proof.minimal_diff_size, 1);

    let pass_twin = fx.twin(proof.pass_twin.as_ref());
    let fail_twin = fx.twin(proof.fail_twin.as_ref());
    assert_ne!(fail_twin.run_id, "orig", "the original run must not stand in for the failing twin");
    assert!(pass_twin.status.is_pass());
    assert!(!pass_twin.perturbations.stale_reads);
    assert!(pass_twin.perturbations.gc_chaos);
    assert_eq!(fail_twin.status, RunStatus::Fail);
    assert!(fail_twin.perturbations.stale_reads);
    assert!(fail_twin.perturbations.gc_chaos);
    assert_eq!(
        factor_contrast_fields(&spec_of(&pass_twin), &spec_of(&fail_twin)),
        vec!["staleReads".to_string()]
    );
    assert!(!proof.minimal_events_diff.is_empty());

    // FULL, CLEAN, FULL-minus-gcChaos (fails: rejected), FULL-minus-staleReads, CLEAN-plus-staleReads, 4 replays.
    assert_eq!(proof.probes_executed, 9);
    assert_eq!(fx.calls(), 9);
    // The original, the five executed runs and the four replays, each once.
    assert_eq!(proof.outcome_breakdown.target_failure, 6);
    assert_eq!(proof.outcome_breakdown.target_pass, 4);
}

/// The failure does not need A: every configuration fails except, by coincidence, exactly FULL minus A ({gcChaos}).
/// The old code already ran the clean baseline first, so this is a non-regression test.
/// Before: INCONCLUSIVE `baseline_also_fails`. After: INCONCLUSIVE `baseline_also_fails`.
#[test]
fn adv_factor_clean_baseline_fails_is_not_sufficient() {
    let fx = Fixture::new(
        json!([when(json!({"gcChaos": true, "staleReads": false}), pass())]),
        bug(),
        &["gcChaos", "staleReads"],
    );
    let proof = fx.prove(64);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
    assert_eq!(proof.cause_kind, "baseline_also_fails", "{}", proof.explanation);
    assert!(proof.pass_twin.is_none() && proof.fail_twin.is_none());
    assert!(!proof.necessity_proven && !proof.sufficiency_proven);
    // FULL (fails like the original) and CLEAN (fails): nothing else is launched.
    assert_eq!(proof.probes_executed, 2);
    assert_eq!(fx.calls(), 2);
}

/// The original failure does not reproduce: the worker fails only for {staleReads} without gcChaos, so the full
/// configuration {gcChaos, staleReads} passes when re-executed.
/// Before: PROVEN_PERTURBATION_CAUSAL from the stale original (pass twin {gcChaos}, fail twin {staleReads}).
/// After: INCONCLUSIVE `original_not_reproduced` after one probe.
#[test]
fn adv_factor_original_not_reproduced_is_inconclusive() {
    let fx = Fixture::new(
        json!([when(json!({"staleReads": true, "gcChaos": false}), bug())]),
        pass(),
        &["gcChaos", "staleReads"],
    );
    let proof = fx.prove(64);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
    assert_eq!(proof.cause_kind, "original_not_reproduced", "{}", proof.explanation);
    assert!(
        proof.explanation.contains(&format!("status {}", RunStatus::Pass)),
        "{}",
        proof.explanation
    );
    assert!(proof.pass_twin.is_none() && proof.fail_twin.is_none());
    assert_eq!(proof.probes_executed, 1);
    assert_eq!(fx.calls(), 1);
    assert_eq!(proof.outcome_breakdown.target_pass, 1);
}

/// The failure needs A AND B: removing either one passes, adding either one alone to the clean baseline passes.
/// Before: INCONCLUSIVE `no_single_perturbation_witness`. After: the same, with both candidates rejected as not
/// sufficient; never PROVEN.
#[test]
fn adv_factor_conjunction_of_two_factors_is_not_single() {
    let fx = Fixture::new(
        json!([when(json!({"staleReads": true, "gcChaos": true}), bug())]),
        pass(),
        &["gcChaos", "staleReads"],
    );
    let proof = fx.prove(64);
    assert!(!proof.verdict.is_proven(), "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "no_single_perturbation_witness");
    assert!(
        proof.explanation.contains("factor_not_sufficient=2"),
        "{}",
        proof.explanation
    );
    // FULL, CLEAN, then FULL-minus and CLEAN-plus for each factor; no replays without a witness.
    assert_eq!(proof.probes_executed, 6);
}

/// CLEAN plus A fails, but with a different failure (`ValueError`) than the original's assertion; only the full
/// configuration fails the original way.
/// Before: INCONCLUSIVE `no_single_perturbation_witness` (the old code already compared failure identity on
/// CLEAN plus A). After: INCONCLUSIVE, the candidate rejected as `incidental_failure`.
#[test]
fn adv_factor_incidental_failure_on_clean_plus_a_is_rejected() {
    let other = json!({"status": "fail", "kind": "assertion", "message": "ValueError: cache poisoned", "detail": "poisoned"});
    let fx = Fixture::new(
        json!([
            when(json!({"staleReads": true, "gcChaos": true}), bug()),
            when(json!({"staleReads": true}), other)
        ]),
        pass(),
        &["gcChaos", "staleReads"],
    );
    let proof = fx.prove(64);
    assert!(!proof.verdict.is_proven(), "{}", proof.explanation);
    assert_eq!(proof.cause_kind, "no_single_perturbation_witness");
    assert!(proof.explanation.contains("incidental_failure=1"), "{}", proof.explanation);
    // gcChaos: FULL minus gcChaos = {staleReads} fails, so gcChaos is not necessary.
    assert!(proof.explanation.contains("factor_not_necessary=1"), "{}", proof.explanation);
}

/// One active factor: FULL minus A is CLEAN and CLEAN plus A is FULL, so the two contrasts are one pair.
/// Before: PROVEN with 3 executed runs (baseline, leave-one-out, single factor) and 2 replays (probesExecuted 5).
/// After: PROVEN with exactly 2 executed runs and 2 replays.
#[test]
fn adv_factor_single_active_factor_uses_two_runs() {
    let fx = Fixture::new(json!([when(json!({"staleReads": true}), bug())]), pass(), &["staleReads"]);
    let proof = fx.prove(64);
    assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal, "{}", proof.explanation);
    assert_eq!(proof.factor.as_ref().unwrap().name, "staleReads");
    assert_eq!(proof.probes_executed, 4);
    assert_eq!(fx.calls(), 4);
    // The original, FULL and its replay; CLEAN and its replay.
    assert_eq!(proof.outcome_breakdown.target_failure, 3);
    assert_eq!(proof.outcome_breakdown.target_pass, 2);
    let pass_twin = fx.twin(proof.pass_twin.as_ref());
    let fail_twin = fx.twin(proof.fail_twin.as_ref());
    assert_ne!(fail_twin.run_id, "orig");
    assert_eq!(
        factor_contrast_fields(&spec_of(&pass_twin), &spec_of(&fail_twin)),
        vec!["staleReads".to_string()]
    );
}

/// The budget must cover every run and replay a candidate still needs before it starts.
/// Before: max_probes 7 and 8 both PROVEN after 6 probes (replays charged after the fact). After: 7 is
/// `probe_budget_exhausted` with nothing launched (the first candidate needs 8); 8 stops after the first
/// candidate is rejected (3 runs) because the second still needs 6.
#[test]
fn adv_factor_budget_too_small_is_probe_budget_exhausted() {
    let rules = json!([when(json!({"staleReads": true}), bug())]);
    let fx = Fixture::new(rules.clone(), pass(), &["gcChaos", "staleReads"]);
    let proof = fx.prove(7);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
    assert_eq!(proof.cause_kind, "probe_budget_exhausted", "{}", proof.explanation);
    assert_eq!(proof.probes_executed, 0);
    assert_eq!(fx.calls(), 0);

    let fx = Fixture::new(rules, pass(), &["gcChaos", "staleReads"]);
    let proof = fx.prove(8);
    assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
    assert_eq!(proof.cause_kind, "probe_budget_exhausted", "{}", proof.explanation);
    assert_eq!(proof.probes_executed, 3);
    assert_eq!(fx.calls(), 3);
    assert!(proof.probes_executed <= 8);
}

/// The contrast helper names every differing factor field, including overlay variables, and the single-factor
/// check accepts only the candidate's own field plus its own overlay keys.
#[test]
fn adv_factor_contrast_helper_names_every_differing_field() {
    let tmp = tempdir().unwrap();
    let store = RunStore::new(tmp.path().join("runs"));
    let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
    write_mock_run(&store, "base", RunStatus::Fail, 1, &events, None, Some(true));
    let (rec, _) = store.read_run_record("base").unwrap();
    let base = spec_of(&rec);

    let mut two = base.clone();
    two.req.perturbations.gc_chaos = true;
    two.req.perturbations.stale_reads = true;
    assert_eq!(
        factor_contrast_fields(&base, &two),
        vec!["gcChaos".to_string(), "staleReads".to_string()]
    );

    let mut tz = base.clone();
    tz.req.timezone = "Asia/Tokyo".to_string();
    tz.env = vec![("TZ".to_string(), "Asia/Tokyo".to_string())];
    let diff = factor_contrast_fields(&base, &tz);
    assert_eq!(diff, vec!["timezone".to_string(), "env:TZ".to_string()]);
    let cand = FactorCandidate {
        field: "timezone".to_string(),
        env_keys: vec!["TZ".to_string()],
        full_minus: base.clone(),
        clean_plus: tz.clone(),
    };
    assert!(is_single_factor_contrast(&diff, &cand));

    let mut tz_and_seed = tz.clone();
    tz_and_seed.req.seed += 1;
    let diff = factor_contrast_fields(&base, &tz_and_seed);
    assert!(diff.contains(&"seed".to_string()));
    assert!(!is_single_factor_contrast(&diff, &cand));
    assert!(!is_single_factor_contrast(&[], &cand));
}
