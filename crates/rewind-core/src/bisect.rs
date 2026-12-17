use crate::prng::{SplitMix64, TEST_ORDER_SALT};
use crate::schema::OutcomeClass;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Configuration for test-order pollution delta-debugging.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectConfig {
    /// Optional explicit victim test; if `None`, the failing victim is discovered via binary search.
    pub victim: Option<String>,
    /// Optional deterministic seed used to shuffle `tests` via `SplitMix64` before bisecting.
    pub test_order_seed: Option<u64>,
    /// Maximum number of uncached runner invocations permitted during bisection.
    pub max_runs: usize,
}

impl Default for BisectConfig {
    fn default() -> Self {
        Self {
            victim: None,
            test_order_seed: None,
            max_runs: 100,
        }
    }
}

/// Outcome of executing a single candidate test sequence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectOutcome {
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_class: Option<OutcomeClass>,
    pub run_id: Option<String>,
    pub failure_message: Option<String>,
}

impl BisectOutcome {
    /// Return the effective [`OutcomeClass`], falling back to `TargetPass`/`TargetFailure`
    /// derived from `passed` when `outcome_class` is `None`.
    pub fn effective_outcome_class(&self) -> OutcomeClass {
        self.outcome_class.unwrap_or(if self.passed {
            OutcomeClass::TargetPass
        } else {
            OutcomeClass::TargetFailure
        })
    }

    /// Returns `true` when this probe is invalid (infrastructure, harness, instrumentation,
    /// target-not-reached, or step-budget exhaustion).
    pub fn is_invalid_probe(&self) -> bool {
        !self.effective_outcome_class().is_valid_run()
    }

    /// Returns `true` iff this probe represents a valid `TargetPass`.
    pub fn is_valid_pass(&self) -> bool {
        self.effective_outcome_class() == OutcomeClass::TargetPass
    }
}

/// Outcome of executing a single candidate test sequence with optional per-test attribution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VictimBisectOutcome {
    pub outcome: BisectOutcome,
    /// Explicit per-test verdict for the victim test, when known by the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub victim_failed: Option<bool>,
    /// Test identifiers observed passing during this execution (e.g. from JUnit XML or pytest).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_tests: Vec<String>,
    /// Test identifiers observed failing during this execution (e.g. from JUnit XML or pytest).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<String>,
}

impl VictimBisectOutcome {
    /// Wrap a [`BisectOutcome`] without explicit per-test attribution.
    pub fn from_outcome(outcome: BisectOutcome) -> Self {
        Self {
            outcome,
            victim_failed: None,
            passed_tests: Vec::new(),
            failed_tests: Vec::new(),
        }
    }

    pub fn effective_outcome_class(&self) -> OutcomeClass {
        self.outcome.effective_outcome_class()
    }

    pub fn is_invalid_probe(&self) -> bool {
        self.outcome.is_invalid_probe()
    }

    pub fn is_valid_pass(&self) -> bool {
        self.outcome.is_valid_pass()
    }

    /// Returns `Some(true)` if per-test attribution confirms `victim` failed,
    /// `Some(false)` if explicit `victim_failed`, a direct `passed_tests` match, or an aggregate
    /// pass for a class-level victim confirms `victim` did not fail, or `None` when `victim` has
    /// no recorded outcome (including when a class-level victim only has partial method passes
    /// in a failing aggregate run).
    pub fn victim_reproduced_failure(&self, victim: &str) -> Option<bool> {
        if let Some(vf) = self.victim_failed {
            return Some(vf);
        }
        let matches_victim = |t: &str| {
            test_id_matches(t, victim) || crate::repro::test_id_matches_victim(t, victim)
        };
        if self.failed_tests.iter().any(|t| matches_victim(t)) {
            return Some(true);
        }
        if self.passed_tests.iter().any(|t| test_id_matches(t, victim)) {
            return Some(false);
        }
        if self.is_valid_pass()
            && self
                .passed_tests
                .iter()
                .any(|t| crate::repro::test_id_matches_victim(t, victim))
        {
            return Some(false);
        }
        None
    }
}

/// Single step recorded in the bisection evaluation history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectTraceEntry {
    pub step: usize,
    pub tests: Vec<String>,
    pub passed: bool,
    pub cached: bool,
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_class: Option<OutcomeClass>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OrderDependencyKind {
    Victim,
    Brittle,
}

/// Final delta-debugging report identifying the minimal failing test order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectReport {
    /// `"found_pair" | "found_minimal_set" | "standalone_failure" | "all_passed" | "budget_exhausted" | "inconclusive"`
    pub status: String,
    pub initial_order: Vec<String>,
    pub minimal_order: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_kind: Option<OrderDependencyKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_setters: Vec<String>,
    pub polluter: Option<String>,
    pub polluters: Vec<String>,
    pub victim: Option<String>,
    pub runs_executed: usize,
    pub cache_hits: usize,
    pub truncated_by_budget: bool,
    pub minimal_failing_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_outcome_class: Option<OutcomeClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_run_id: Option<String>,
    pub failure_message: Option<String>,
    pub history: Vec<BisectTraceEntry>,
}

/// Deterministically shuffle a test list using `SplitMix64(seed ^ TEST_ORDER_SALT)` and Fisher-Yates.
pub fn shuffle_tests_with_seed(tests: &[String], seed: u64) -> Vec<String> {
    let mut out = tests.to_vec();
    if out.len() <= 1 {
        return out;
    }
    let mut rng = SplitMix64::new(seed ^ TEST_ORDER_SALT);
    for i in (1..out.len()).rev() {
        let j = rng.next_bound((i + 1) as u64) as usize;
        out.swap(i, j);
    }
    out
}

enum EvalResult {
    Outcome(VictimBisectOutcome),
    InvalidProbe(VictimBisectOutcome),
    BudgetExhausted,
}

struct Evaluator<F> {
    runner: F,
    max_runs: usize,
    runs_executed: usize,
    cache_hits: usize,
    cache: HashMap<Vec<String>, VictimBisectOutcome>,
    history: Vec<BisectTraceEntry>,
}

impl<F> Evaluator<F>
where
    F: FnMut(&[String]) -> Result<VictimBisectOutcome>,
{
    fn new(runner: F, max_runs: usize) -> Self {
        Self {
            runner,
            max_runs,
            runs_executed: 0,
            cache_hits: 0,
            cache: HashMap::new(),
            history: Vec::new(),
        }
    }

    fn cached_is_valid_pass(&self, seq: &[String]) -> Option<bool> {
        self.cache.get(seq).map(|o| o.is_valid_pass())
    }

    fn eval(&mut self, seq: &[String]) -> Result<EvalResult> {
        let key = seq.to_vec();
        if let Some(cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            self.history.push(BisectTraceEntry {
                step: self.history.len() + 1,
                tests: key,
                passed: cached.is_valid_pass(),
                cached: true,
                run_id: cached.outcome.run_id.clone(),
                outcome_class: Some(cached.effective_outcome_class()),
            });
            return Ok(EvalResult::Outcome(cached.clone()));
        }

        if self.runs_executed >= self.max_runs {
            return Ok(EvalResult::BudgetExhausted);
        }

        self.runs_executed += 1;
        let outcome = (self.runner)(seq)?;
        self.history.push(BisectTraceEntry {
            step: self.history.len() + 1,
            tests: key.clone(),
            passed: outcome.is_valid_pass(),
            cached: false,
            run_id: outcome.outcome.run_id.clone(),
            outcome_class: Some(outcome.effective_outcome_class()),
        });

        if outcome.is_invalid_probe() {
            if self.runs_executed < self.max_runs {
                self.runs_executed += 1;
                let retry = (self.runner)(seq)?;
                self.history.push(BisectTraceEntry {
                    step: self.history.len() + 1,
                    tests: key.clone(),
                    passed: retry.is_valid_pass(),
                    cached: false,
                    run_id: retry.outcome.run_id.clone(),
                    outcome_class: Some(retry.effective_outcome_class()),
                });
                if !retry.is_invalid_probe() {
                    self.cache.insert(key, retry.clone());
                    return Ok(EvalResult::Outcome(retry));
                }
                return Ok(EvalResult::InvalidProbe(retry));
            }
            return Ok(EvalResult::InvalidProbe(outcome));
        }

        self.cache.insert(key, outcome.clone());
        Ok(EvalResult::Outcome(outcome))
    }

    fn build_report(
        self,
        status: &str,
        initial_order: Vec<String>,
        minimal_order: Vec<String>,
        polluter: Option<String>,
        polluters: Vec<String>,
        victim: Option<String>,
        truncated_by_budget: bool,
        minimal_failing_run_id: Option<String>,
        failure_message: Option<String>,
    ) -> BisectReport {
        BisectReport {
            dependency_kind: (!polluters.is_empty()).then_some(OrderDependencyKind::Victim),
            state_setters: Vec::new(),
            status: status.to_string(),
            initial_order,
            minimal_order,
            polluter,
            polluters,
            victim,
            runs_executed: self.runs_executed,
            cache_hits: self.cache_hits,
            truncated_by_budget,
            minimal_failing_run_id,
            invalid_outcome_class: None,
            invalid_run_id: None,
            failure_message,
            history: self.history,
        }
    }

    fn build_inconclusive_report(
        self,
        initial_order: Vec<String>,
        invalid: VictimBisectOutcome,
    ) -> BisectReport {
        let cls = invalid.effective_outcome_class();
        let rid = invalid.outcome.run_id.as_deref().unwrap_or("none");
        let detail = invalid
            .outcome
            .failure_message
            .as_deref()
            .filter(|m| !m.is_empty())
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        let failure_message = Some(format!(
            "inconclusive: probe returned invalid outcome '{}' (run_id={}{})",
            cls.as_str(),
            rid,
            detail
        ));
        BisectReport {
            status: "inconclusive".to_string(),
            initial_order,
            minimal_order: Vec::new(),
            dependency_kind: None,
            state_setters: Vec::new(),
            polluter: None,
            polluters: Vec::new(),
            victim: None,
            runs_executed: self.runs_executed,
            cache_hits: self.cache_hits,
            truncated_by_budget: false,
            minimal_failing_run_id: None,
            invalid_outcome_class: Some(cls),
            invalid_run_id: invalid.outcome.run_id,
            failure_message,
            history: self.history,
        }
    }
}

fn short_test_name(test_id: &str) -> Option<&str> {
    if let Some((_, after)) = test_id.rsplit_once('#') {
        return (!after.is_empty()).then_some(after);
    }
    if let Some((_, after)) = test_id.rsplit_once("::") {
        return (!after.is_empty()).then_some(after);
    }
    if test_id.contains('/') || test_id.contains('\\') || test_id.ends_with(".py") {
        return None;
    }
    if let Some((_, after)) = test_id.rsplit_once('.') {
        return (!after.is_empty()).then_some(after);
    }
    None
}

pub fn test_id_matches(observed: &str, expected: &str) -> bool {
    let observed = crate::repro::normalize_test_id(observed);
    let expected = crate::repro::normalize_test_id(expected);
    if observed.is_empty() || expected.is_empty() {
        return false;
    }
    if observed == expected {
        return true;
    }
    let obs_qualified = observed.contains('#') || observed.contains("::");
    let exp_qualified = expected.contains('#') || expected.contains("::");
    if !obs_qualified && exp_qualified && short_test_name(expected) == Some(observed) {
        return true;
    }
    if obs_qualified && !exp_qualified && short_test_name(observed) == Some(expected) {
        return true;
    }
    false
}

fn message_mentions_token(msg: &str, token: &str) -> bool {
    if token.is_empty() || msg.is_empty() {
        return false;
    }
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut offset = 0usize;
    while let Some(rel) = msg[offset..].find(token) {
        let start = offset + rel;
        let end = start + token.len();
        let prev_ok = msg[..start].chars().next_back().is_none_or(|c| !is_ident(c));
        let next_ok = msg[end..].chars().next().is_none_or(|c| !is_ident(c));
        if prev_ok && next_ok {
            return true;
        }
        offset = end;
    }
    false
}

/// Returns `true` when `failure_message` explicitly names a bystander test from `prefix_tests`
/// (other than `victim`) and does NOT name `victim`.
fn failure_targets_bystander_only(
    failure_message: Option<&str>,
    victim: &str,
    prefix_tests: &[String],
) -> bool {
    let Some(msg) = failure_message.map(str::trim).filter(|m| !m.is_empty()) else {
        return false;
    };
    let victim_short = short_test_name(victim);
    if message_mentions_token(msg, victim)
        || victim_short.is_some_and(|s| message_mentions_token(msg, s))
    {
        return false;
    }
    for test in prefix_tests {
        if test == victim {
            continue;
        }
        if message_mentions_token(msg, test) {
            return true;
        }
        if let Some(short) = short_test_name(test) {
            if short.len() >= 2
                && short != victim
                && victim_short != Some(short)
                && message_mentions_token(msg, short)
            {
                return true;
            }
        }
    }
    false
}

enum CandidateCheck {
    Accept(VictimBisectOutcome),
    Reject,
    InvalidProbe(VictimBisectOutcome),
    BudgetExhausted,
}

#[allow(clippy::too_many_arguments)]
fn check_ddmin_candidate<F>(
    eval: &mut Evaluator<F>,
    best_prefix: &[String],
    sub: &[String],
    is_prefix_from_start: bool,
    victim: &str,
    is_brittle_mode: bool,
    best_prefix_passes_alone: &mut Option<bool>,
) -> Result<CandidateCheck>
where
    F: FnMut(&[String]) -> Result<VictimBisectOutcome>,
{
    let cand = with_victim(sub, victim);
    let out = match eval.eval(&cand)? {
        EvalResult::BudgetExhausted => return Ok(CandidateCheck::BudgetExhausted),
        EvalResult::InvalidProbe(bad) => return Ok(CandidateCheck::InvalidProbe(bad)),
        EvalResult::Outcome(out) => out,
    };

    if is_brittle_mode {
        if out.is_valid_pass() || out.victim_reproduced_failure(victim) == Some(false) {
            return Ok(CandidateCheck::Accept(out));
        }
        return Ok(CandidateCheck::Reject);
    }

    if out.is_valid_pass() {
        return Ok(CandidateCheck::Reject);
    }

    if let Some(victim_failed) = out.victim_reproduced_failure(victim) {
        if !victim_failed {
            return Ok(CandidateCheck::Reject);
        }
        return Ok(CandidateCheck::Accept(out));
    }

    if !out.failed_tests.is_empty() {
        return Ok(CandidateCheck::Reject);
    }

    if failure_targets_bystander_only(out.outcome.failure_message.as_deref(), victim, sub) {
        return Ok(CandidateCheck::Reject);
    }

    if !sub.is_empty() {
        if best_prefix_passes_alone.is_none() {
            match eval.eval(best_prefix)? {
                EvalResult::BudgetExhausted => return Ok(CandidateCheck::BudgetExhausted),
                EvalResult::InvalidProbe(bad) => return Ok(CandidateCheck::InvalidProbe(bad)),
                EvalResult::Outcome(prefix_out) => {
                    *best_prefix_passes_alone = Some(prefix_out.is_valid_pass());
                }
            }
        }
        if *best_prefix_passes_alone == Some(false)
            || (*best_prefix_passes_alone == Some(true) && !is_prefix_from_start)
        {
            match eval.eval(sub)? {
                EvalResult::BudgetExhausted => return Ok(CandidateCheck::BudgetExhausted),
                EvalResult::InvalidProbe(bad) => return Ok(CandidateCheck::InvalidProbe(bad)),
                EvalResult::Outcome(sub_out) if !sub_out.is_valid_pass() => {
                    return Ok(CandidateCheck::Reject);
                }
                EvalResult::Outcome(_) => {}
            }
        }
    }

    Ok(CandidateCheck::Accept(out))
}

fn solo_failure_contradiction_message(out: &VictimBisectOutcome, victim: &str) -> Option<String> {
    let attr = out.victim_reproduced_failure(victim);
    if attr == Some(false) {
        return Some(format!(
            "inconclusive: solo probe [{}] failed, but per-test attribution recorded '{}' as passing",
            victim, victim
        ));
    }
    if !out.failed_tests.is_empty() && attr != Some(true) {
        return Some(format!(
            "inconclusive: solo probe [{}] failed, but per-test attribution [{}] did not confirm '{}'",
            victim,
            out.failed_tests.join(", "),
            victim
        ));
    }
    None
}

fn with_victim(prefix: &[String], victim: &str) -> Vec<String> {
    let mut seq = Vec::with_capacity(prefix.len() + 1);
    seq.extend_from_slice(prefix);
    seq.push(victim.to_string());
    seq
}

/// Minimize a failing test execution sequence into a minimal `(polluter(s), victim)` order
/// using binary search prefix isolation and Zeller & Hildebrandt's `ddmin` delta-debugging.
pub fn bisect_test_order<F>(
    tests: &[String],
    cfg: &BisectConfig,
    mut runner: F,
) -> Result<BisectReport>
where
    F: FnMut(&[String]) -> Result<BisectOutcome>,
{
    bisect_test_order_with_victim_outcomes(tests, cfg, move |seq| {
        Ok(VictimBisectOutcome::from_outcome(runner(seq)?))
    })
}

/// Minimize a failing test execution sequence using per-test victim attribution when available.
pub fn bisect_test_order_with_victim_outcomes<F>(
    tests: &[String],
    cfg: &BisectConfig,
    runner: F,
) -> Result<BisectReport>
where
    F: FnMut(&[String]) -> Result<VictimBisectOutcome>,
{
    if tests.is_empty() {
        bail!("bisect_test_order requires at least one test");
    }
    if cfg.max_runs == 0 {
        bail!("bisect_test_order requires max_runs >= 1");
    }

    let initial_order = match cfg.test_order_seed {
        Some(seed) => shuffle_tests_with_seed(tests, seed),
        None => tests.to_vec(),
    };

    let mut eval = Evaluator::new(runner, cfg.max_runs);

    // A passing suite can mask a standalone failure. Probe each possible
    // dependent test, retaining the original prefix for minimization.
    let mut target = cfg.victim.clone();
    let suite = if target.is_none() {
        Some(eval.eval(&initial_order)?)
    } else {
        None
    };
    if matches!(&suite, Some(EvalResult::Outcome(o)) if o.is_valid_pass()) {
        for test in initial_order.iter().skip(1) {
            match eval.eval(std::slice::from_ref(test))? {
                EvalResult::Outcome(o) if !o.is_valid_pass() => {
                    if let Some(failure_message) = solo_failure_contradiction_message(&o, test) {
                        return Ok(eval.build_report(
                            "inconclusive",
                            initial_order,
                            Vec::new(),
                            None,
                            Vec::new(),
                            None,
                            false,
                            None,
                            Some(failure_message),
                        ));
                    }
                    target = Some(test.clone());
                    break;
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::BudgetExhausted => {
                    return Ok(eval.build_report(
                        "budget_exhausted",
                        initial_order,
                        vec![],
                        None,
                        vec![],
                        None,
                        true,
                        None,
                        None,
                    ))
                }
                EvalResult::Outcome(_) => {}
            }
        }
    }
    let mut brittle_failure = None;
    let (
        victim,
        mut best_prefix,
        mut best_run_id,
        mut best_failure_message,
        mut best_victim_attributed,
        mut best_bystander_only_failed_tests,
        mut best_prefix_proven_passing,
        mut best_brittle_confirmed,
    ) =
        if let Some(ref explicit_victim) = target {
            let prefix: Vec<String> =
                if let Some(pos) = initial_order.iter().position(|t| t == explicit_victim) {
                    initial_order[..pos].to_vec()
                } else {
                    initial_order
                        .iter()
                        .filter(|t| *t != explicit_victim)
                        .cloned()
                        .collect()
                };

            let solo = vec![explicit_victim.clone()];
            match eval.eval(&solo)? {
                EvalResult::BudgetExhausted => {
                    return Ok(eval.build_report(
                        "budget_exhausted",
                        initial_order,
                        Vec::new(),
                        None,
                        Vec::new(),
                        Some(explicit_victim.clone()),
                        true,
                        None,
                        None,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(out) if !out.is_valid_pass() => {
                    if let Some(failure_message) =
                        solo_failure_contradiction_message(&out, explicit_victim)
                    {
                        return Ok(eval.build_report(
                            "inconclusive",
                            initial_order,
                            Vec::new(),
                            None,
                            Vec::new(),
                            cfg.victim.clone(),
                            false,
                            None,
                            Some(failure_message),
                        ));
                    }
                    brittle_failure = Some(out);
                }
                EvalResult::Outcome(_) => {}
            }

            if prefix.is_empty() && brittle_failure.is_some() {
                let out = brittle_failure.take().unwrap();
                return Ok(eval.build_report(
                    "standalone_failure",
                    initial_order,
                    solo,
                    None,
                    vec![],
                    Some(explicit_victim.clone()),
                    false,
                    out.outcome.run_id,
                    out.outcome.failure_message,
                ));
            }
            if prefix.is_empty() {
                return Ok(eval.build_report(
                    "all_passed",
                    initial_order,
                    Vec::new(),
                    None,
                    Vec::new(),
                    Some(explicit_victim.clone()),
                    false,
                    None,
                    None,
                ));
            }

            let full = with_victim(&prefix, explicit_victim);
            match eval.eval(&full)? {
                EvalResult::BudgetExhausted => {
                    return Ok(eval.build_report(
                        "budget_exhausted",
                        initial_order,
                        Vec::new(),
                        None,
                        Vec::new(),
                        Some(explicit_victim.clone()),
                        true,
                        None,
                        None,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(out) => {
                    let victim_attr = out.victim_reproduced_failure(explicit_victim);
                    let bystander_only = victim_attr.is_none()
                        && failure_targets_bystander_only(
                            out.outcome.failure_message.as_deref(),
                            explicit_victim,
                            &prefix,
                        );
                    let bystander_attribution_only =
                        victim_attr.is_none() && !out.failed_tests.is_empty();
                    if brittle_failure.is_some() {
                        if !out.is_valid_pass()
                            && victim_attr != Some(false)
                            && !bystander_only
                            && !bystander_attribution_only
                        {
                            let failure = brittle_failure.take().unwrap();
                            return Ok(eval.build_report(
                                "standalone_failure",
                                initial_order,
                                solo,
                                None,
                                vec![],
                                Some(explicit_victim.clone()),
                                false,
                                failure.outcome.run_id,
                                failure.outcome.failure_message,
                            ));
                        }
                        let brittle_confirmed = out.is_valid_pass() || victim_attr == Some(false);
                        (
                            explicit_victim.clone(),
                            prefix,
                            out.outcome.run_id,
                            out.outcome.failure_message,
                            false,
                            false,
                            false,
                            brittle_confirmed,
                        )
                    } else if out.is_valid_pass()
                        || victim_attr == Some(false)
                        || (bystander_only && out.failed_tests.is_empty())
                    {
                        return Ok(eval.build_report(
                            "all_passed",
                            initial_order,
                            Vec::new(),
                            None,
                            Vec::new(),
                            Some(explicit_victim.clone()),
                            false,
                            None,
                            None,
                        ));
                    } else {
                        (
                            explicit_victim.clone(),
                            prefix,
                            out.outcome.run_id,
                            out.outcome.failure_message,
                            victim_attr == Some(true),
                            bystander_attribution_only,
                            false,
                            false,
                        )
                    }
                }
            }
        } else {
            let full_out = match suite.expect("discovery evaluated the suite") {
                EvalResult::BudgetExhausted => {
                    return Ok(eval.build_report(
                        "budget_exhausted",
                        initial_order,
                        Vec::new(),
                        None,
                        Vec::new(),
                        None,
                        true,
                        None,
                        None,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(out) => out,
            };

            if full_out.is_valid_pass() {
                return Ok(eval.build_report(
                    "all_passed",
                    initial_order,
                    Vec::new(),
                    None,
                    Vec::new(),
                    None,
                    false,
                    None,
                    None,
                ));
            }

            let mut best_fail_seq = initial_order.clone();
            let mut best_fail_out = full_out;

            match eval.eval(&initial_order[..1])? {
                EvalResult::BudgetExhausted => {
                    return Ok(eval.build_report(
                        "budget_exhausted",
                        initial_order,
                        best_fail_seq,
                        None,
                        Vec::new(),
                        None,
                        true,
                        best_fail_out.outcome.run_id,
                        best_fail_out.outcome.failure_message,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(first_out) if !first_out.is_valid_pass() => {
                    let v = initial_order[0].clone();
                    if let Some(failure_message) =
                        solo_failure_contradiction_message(&first_out, &v)
                    {
                        return Ok(eval.build_report(
                            "inconclusive",
                            initial_order,
                            Vec::new(),
                            None,
                            Vec::new(),
                            None,
                            false,
                            None,
                            Some(failure_message),
                        ));
                    }
                    return Ok(eval.build_report(
                        "standalone_failure",
                        initial_order,
                        vec![v.clone()],
                        None,
                        Vec::new(),
                        Some(v),
                        false,
                        first_out.outcome.run_id,
                        first_out.outcome.failure_message,
                    ));
                }
                EvalResult::Outcome(_) => {}
            }

            let mut lo = 1usize; // initial_order[..1] passed
            let mut hi = initial_order.len(); // initial_order[..hi] failed
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                match eval.eval(&initial_order[..mid])? {
                    EvalResult::BudgetExhausted => {
                        return Ok(eval.build_report(
                            "budget_exhausted",
                            initial_order,
                            best_fail_seq,
                            None,
                            Vec::new(),
                            None,
                            true,
                            best_fail_out.outcome.run_id,
                            best_fail_out.outcome.failure_message,
                        ));
                    }
                    EvalResult::InvalidProbe(bad) => {
                        return Ok(eval.build_inconclusive_report(initial_order, bad));
                    }
                    EvalResult::Outcome(out) if !out.is_valid_pass() => {
                        hi = mid;
                        best_fail_seq = initial_order[..mid].to_vec();
                        best_fail_out = out;
                    }
                    EvalResult::Outcome(_) => {
                        lo = mid;
                    }
                }
            }

            let k = hi - 1;
            let victim = initial_order[k].clone();
            let prefix = initial_order[..k].to_vec();

            let attr = best_fail_out.victim_reproduced_failure(&victim);
            let contradicts_attribution = attr == Some(false)
                || (!best_fail_out.failed_tests.is_empty() && attr != Some(true))
                || (attr.is_none()
                    && failure_targets_bystander_only(
                        best_fail_out.outcome.failure_message.as_deref(),
                        &victim,
                        &prefix,
                    ));
            if contradicts_attribution {
                let failure_message = if !best_fail_out.failed_tests.is_empty() {
                    Some(format!(
                        "inconclusive: smallest failing prefix [{}] positionally inferred victim '{}', but per-test attribution recorded failure(s) for [{}]",
                        best_fail_seq.join(", "),
                        victim,
                        best_fail_out.failed_tests.join(", ")
                    ))
                } else {
                    Some(format!(
                        "inconclusive: smallest failing prefix [{}] positionally inferred victim '{}', but failure attribution contradicted positional inference",
                        best_fail_seq.join(", "),
                        victim
                    ))
                };
                return Ok(eval.build_report(
                    "inconclusive",
                    initial_order,
                    Vec::new(),
                    None,
                    Vec::new(),
                    None,
                    false,
                    None,
                    failure_message,
                ));
            }

            let solo = vec![victim.clone()];
            match eval.eval(&solo)? {
                EvalResult::BudgetExhausted => {
                    let polluter = if prefix.len() == 1 {
                        Some(prefix[0].clone())
                    } else {
                        None
                    };
                    let minimal_order = with_victim(&prefix, &victim);
                    return Ok(eval.build_report(
                        "budget_exhausted",
                        initial_order,
                        minimal_order,
                        polluter,
                        prefix,
                        Some(victim),
                        true,
                        best_fail_out.outcome.run_id,
                        best_fail_out.outcome.failure_message,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(out) if !out.is_valid_pass() => {
                    if let Some(failure_message) = solo_failure_contradiction_message(&out, &victim)
                    {
                        return Ok(eval.build_report(
                            "inconclusive",
                            initial_order,
                            Vec::new(),
                            None,
                            Vec::new(),
                            None,
                            false,
                            None,
                            Some(failure_message),
                        ));
                    }
                    return Ok(eval.build_report(
                        "standalone_failure",
                        initial_order,
                        solo,
                        None,
                        Vec::new(),
                        Some(victim),
                        false,
                        out.outcome.run_id,
                        out.outcome.failure_message,
                    ));
                }
                EvalResult::Outcome(_) => {}
            }

            (
                victim,
                prefix,
                best_fail_out.outcome.run_id,
                best_fail_out.outcome.failure_message,
                attr == Some(true),
                false,
                true,
                false,
            )
        };

    // Zeller & Hildebrandt ddmin over `best_prefix`, always appending `victim`.
    let mut best_prefix_passes_alone = eval.cached_is_valid_pass(&best_prefix);
    let mut n = 2usize;
    let mut truncated = false;

    'outer: while best_prefix.len() >= 2 {
        let len = best_prefix.len();
        let n_eff = n.min(len);

        for i in 0..n_eff {
            let start = (i * len) / n_eff;
            let end = ((i + 1) * len) / n_eff;
            let chunk = &best_prefix[start..end];
            match check_ddmin_candidate(
                &mut eval,
                &best_prefix,
                chunk,
                start == 0,
                &victim,
                brittle_failure.is_some(),
                &mut best_prefix_passes_alone,
            )? {
                CandidateCheck::BudgetExhausted => {
                    truncated = true;
                    break 'outer;
                }
                CandidateCheck::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                CandidateCheck::Accept(out) => {
                    let prev_proven =
                        best_prefix_proven_passing || best_prefix_passes_alone == Some(true);
                    let victim_attr = out.victim_reproduced_failure(&victim);
                    best_brittle_confirmed = out.is_valid_pass() || victim_attr == Some(false);
                    best_victim_attributed = victim_attr == Some(true);
                    best_bystander_only_failed_tests =
                        victim_attr.is_none() && !out.failed_tests.is_empty();
                    best_prefix = chunk.to_vec();
                    best_run_id = out.outcome.run_id;
                    best_failure_message = out.outcome.failure_message;
                    best_prefix_passes_alone = eval.cached_is_valid_pass(&best_prefix);
                    best_prefix_proven_passing =
                        best_prefix_passes_alone == Some(true) || (prev_proven && start == 0);
                    n = 2;
                    continue 'outer;
                }
                CandidateCheck::Reject => {}
            }
        }

        if n_eff > 2 {
            for i in 0..n_eff {
                let start = (i * len) / n_eff;
                let end = ((i + 1) * len) / n_eff;
                let mut comp = Vec::with_capacity(len - (end - start));
                comp.extend_from_slice(&best_prefix[..start]);
                comp.extend_from_slice(&best_prefix[end..]);
                match check_ddmin_candidate(
                    &mut eval,
                    &best_prefix,
                    &comp,
                    end == len,
                    &victim,
                    brittle_failure.is_some(),
                    &mut best_prefix_passes_alone,
                )? {
                    CandidateCheck::BudgetExhausted => {
                        truncated = true;
                        break 'outer;
                    }
                    CandidateCheck::InvalidProbe(bad) => {
                        return Ok(eval.build_inconclusive_report(initial_order, bad));
                    }
                    CandidateCheck::Accept(out) => {
                        let prev_proven =
                            best_prefix_proven_passing || best_prefix_passes_alone == Some(true);
                        let victim_attr = out.victim_reproduced_failure(&victim);
                        best_brittle_confirmed = out.is_valid_pass() || victim_attr == Some(false);
                        best_victim_attributed = victim_attr == Some(true);
                        best_bystander_only_failed_tests =
                            victim_attr.is_none() && !out.failed_tests.is_empty();
                        best_prefix = comp;
                        best_run_id = out.outcome.run_id;
                        best_failure_message = out.outcome.failure_message;
                        best_prefix_passes_alone = eval.cached_is_valid_pass(&best_prefix);
                        best_prefix_proven_passing =
                            best_prefix_passes_alone == Some(true) || (prev_proven && end == len);
                        n = (n_eff - 1).max(2);
                        continue 'outer;
                    }
                    CandidateCheck::Reject => {}
                }
            }
        }

        if n_eff >= len {
            break;
        }
        n = (n_eff * 2).min(len);
    }

    if brittle_failure.is_none()
        && !truncated
        && !best_victim_attributed
        && best_bystander_only_failed_tests
    {
        let failure_message = Some(format!(
            "inconclusive: candidate sequence [{}] recorded per-test failures only for other tests, not '{}'",
            with_victim(&best_prefix, &victim).join(", "),
            victim
        ));
        return Ok(eval.build_report(
            "inconclusive",
            initial_order,
            Vec::new(),
            None,
            Vec::new(),
            Some(victim),
            false,
            None,
            failure_message,
        ));
    }

    if brittle_failure.is_none()
        && !truncated
        && !best_victim_attributed
        && !best_prefix_proven_passing
        && !best_prefix.is_empty()
    {
        match eval.eval(&best_prefix)? {
            EvalResult::BudgetExhausted => {
                truncated = true;
            }
            EvalResult::InvalidProbe(bad) => {
                return Ok(eval.build_inconclusive_report(initial_order, bad));
            }
            EvalResult::Outcome(prefix_out) if !prefix_out.is_valid_pass() => {
                let failure_message = Some(format!(
                    "inconclusive: candidate prefix [{}] fails independently without '{}' and per-test victim attribution is unavailable",
                    best_prefix.join(", "),
                    victim
                ));
                return Ok(eval.build_report(
                    "inconclusive",
                    initial_order,
                    Vec::new(),
                    None,
                    Vec::new(),
                    Some(victim),
                    false,
                    None,
                    failure_message,
                ));
            }
            EvalResult::Outcome(_) => {}
        }
    }
    if brittle_failure.is_some() && !truncated && !best_brittle_confirmed {
        let failure_message = Some(format!(
            "inconclusive: bystander failure masked whether '{}' passed after prefix [{}]",
            victim,
            best_prefix.join(", ")
        ));
        return Ok(eval.build_report(
            "inconclusive",
            initial_order,
            Vec::new(),
            None,
            Vec::new(),
            Some(victim),
            false,
            None,
            failure_message,
        ));
    }

    let minimal_order = with_victim(&best_prefix, &victim);
    let polluter = if best_prefix.len() == 1 {
        Some(best_prefix[0].clone())
    } else {
        None
    };
    let status = if truncated {
        "budget_exhausted"
    } else if best_prefix.len() == 1 {
        "found_pair"
    } else {
        "found_minimal_set"
    };

    if let Some(failure) = brittle_failure {
        let mut report = eval.build_report(
            status,
            initial_order,
            minimal_order,
            None,
            vec![],
            Some(victim),
            truncated,
            failure.outcome.run_id,
            failure.outcome.failure_message,
        );
        report.dependency_kind = Some(OrderDependencyKind::Brittle);
        report.state_setters = best_prefix;
        return Ok(report);
    }
    Ok(eval.build_report(
        status,
        initial_order,
        minimal_order,
        polluter,
        best_prefix,
        Some(victim),
        truncated,
        best_run_id,
        best_failure_message,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tests(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("t{i}")).collect()
    }

    fn outcome(passed: bool, seq: &[String]) -> BisectOutcome {
        BisectOutcome {
            passed,
            outcome_class: Some(if passed {
                OutcomeClass::TargetPass
            } else {
                OutcomeClass::TargetFailure
            }),
            run_id: Some(format!("run_{}", seq.join("_"))),
            failure_message: (!passed).then(|| format!("failed on {}", seq.join(","))),
        }
    }

    #[test]
    fn validates_empty_tests_and_zero_budget() {
        let err1 = bisect_test_order(&[], &BisectConfig::default(), |_| unreachable!()).unwrap_err();
        assert!(err1.to_string().contains("at least one test"));

        let err2 = bisect_test_order(
            &mk_tests(2),
            &BisectConfig {
                max_runs: 0,
                ..Default::default()
            },
            |_| unreachable!(),
        )
        .unwrap_err();
        assert!(err2.to_string().contains("max_runs >= 1"));
    }

    #[test]
    fn finds_single_polluter_in_16_tests() {
        let tests = mk_tests(16);
        let cfg = BisectConfig {
            victim: None,
            test_order_seed: None,
            max_runs: 100,
        };

        // t3 pollutes state so t11 fails if t3 runs before t11.
        let report = bisect_test_order(&tests, &cfg, |seq| {
            let p_idx = seq.iter().position(|t| t == "t3");
            let v_idx = seq.iter().position(|t| t == "t11");
            let passed = !matches!((p_idx, v_idx), (Some(p), Some(v)) if p < v);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(report.status, "found_pair");
        assert_eq!(report.dependency_kind, Some(OrderDependencyKind::Victim));
        assert_eq!(report.polluter.as_deref(), Some("t3"));
        assert_eq!(report.polluters, vec!["t3".to_string()]);
        assert_eq!(report.victim.as_deref(), Some("t11"));
        assert_eq!(
            report.minimal_order,
            vec!["t3".to_string(), "t11".to_string()]
        );
        assert!(!report.truncated_by_budget);
        assert!(report.runs_executed <= 16);
        assert_eq!(
            report.minimal_failing_run_id.as_deref(),
            Some("run_t3_t11")
        );
    }

    #[test]
    fn finds_two_cooperating_polluters() {
        let tests = mk_tests(12);
        let cfg = BisectConfig {
            victim: None,
            test_order_seed: None,
            max_runs: 100,
        };

        // Both t2 and t7 must execute before t10 for t10 to fail.
        let report = bisect_test_order(&tests, &cfg, |seq| {
            let p1 = seq.iter().position(|t| t == "t2");
            let p2 = seq.iter().position(|t| t == "t7");
            let v = seq.iter().position(|t| t == "t10");
            let passed = !matches!((p1, p2, v), (Some(a), Some(b), Some(c)) if a < c && b < c);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(report.status, "found_minimal_set");
        assert_eq!(report.polluter, None);
        assert_eq!(
            report.polluters,
            vec!["t2".to_string(), "t7".to_string()]
        );
        assert_eq!(report.victim.as_deref(), Some("t10"));
        assert_eq!(
            report.minimal_order,
            vec!["t2".to_string(), "t7".to_string(), "t10".to_string()]
        );
        assert!(!report.truncated_by_budget);
    }

    #[test]
    fn explicit_victim_skips_binary_search_and_minimizes_prefix() {
        let tests = mk_tests(10);
        let cfg = BisectConfig {
            victim: Some("t8".to_string()),
            test_order_seed: None,
            max_runs: 50,
        };

        // t1 pollutes t8, and t9 is after t8 (should not even be included in prefix).
        let report = bisect_test_order(&tests, &cfg, |seq| {
            let p = seq.iter().position(|t| t == "t1");
            let v = seq.iter().position(|t| t == "t8");
            let passed = !matches!((p, v), (Some(a), Some(b)) if a < b);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(report.status, "found_pair");
        assert_eq!(report.polluter.as_deref(), Some("t1"));
        assert_eq!(report.victim.as_deref(), Some("t8"));
        assert_eq!(
            report.minimal_order,
            vec!["t1".to_string(), "t8".to_string()]
        );
        assert!(report.history.iter().all(|h| !h.tests.contains(&"t9".to_string())));
    }

    #[test]
    fn detects_standalone_failure() {
        let tests = mk_tests(8);

        // Standalone victim via discovery
        let report1 = bisect_test_order(&tests, &BisectConfig::default(), |seq| {
            let passed = !seq.iter().any(|t| t == "t4");
            Ok(outcome(passed, seq))
        })
        .unwrap();
        assert_eq!(report1.status, "standalone_failure");
        assert_eq!(report1.victim.as_deref(), Some("t4"));
        assert_eq!(report1.minimal_order, vec!["t4".to_string()]);
        assert!(report1.polluters.is_empty());

        // Standalone victim when index 0 fails
        let report2 = bisect_test_order(&tests, &BisectConfig::default(), |seq| {
            let passed = !seq.iter().any(|t| t == "t0");
            Ok(outcome(passed, seq))
        })
        .unwrap();
        assert_eq!(report2.status, "standalone_failure");
        assert_eq!(report2.victim.as_deref(), Some("t0"));
        assert_eq!(report2.minimal_order, vec!["t0".to_string()]);

        // Standalone explicit victim
        let report3 = bisect_test_order(
            &tests,
            &BisectConfig {
                victim: Some("t5".to_string()),
                ..Default::default()
            },
            |seq| {
                let passed = !seq.iter().any(|t| t == "t5");
                Ok(outcome(passed, seq))
            },
        )
        .unwrap();
        assert_eq!(report3.status, "standalone_failure");
        assert_eq!(report3.victim.as_deref(), Some("t5"));
        assert_eq!(report3.runs_executed, 2);
    }

    #[test]
    fn reports_all_passed_when_no_failure_occurs() {
        let tests = mk_tests(6);
        let report = bisect_test_order(&tests, &BisectConfig::default(), |seq| {
            Ok(outcome(true, seq))
        })
        .unwrap();
        assert_eq!(report.status, "all_passed");
        assert!(report.minimal_order.is_empty());
        assert_eq!(report.runs_executed, tests.len());

        let report_explicit = bisect_test_order(
            &tests,
            &BisectConfig {
                victim: Some("t3".to_string()),
                ..Default::default()
            },
            |seq| Ok(outcome(true, seq)),
        )
        .unwrap();
        assert_eq!(report_explicit.status, "all_passed");
        assert_eq!(report_explicit.victim.as_deref(), Some("t3"));
        assert_eq!(report_explicit.runs_executed, 2);
    }

    #[test]
    fn truncates_cleanly_on_budget_exhaustion() {
        let tests = mk_tests(16);
        let cfg = BisectConfig {
            victim: None,
            test_order_seed: None,
            max_runs: 5,
        };

        let report = bisect_test_order(&tests, &cfg, |seq| {
            let p = seq.iter().position(|t| t == "t2");
            let v = seq.iter().position(|t| t == "t14");
            let passed = !matches!((p, v), (Some(a), Some(b)) if a < b);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(report.status, "budget_exhausted");
        assert!(report.truncated_by_budget);
        assert_eq!(report.runs_executed, 5);
        assert!(!report.minimal_order.is_empty());
        assert!(report.minimal_failing_run_id.is_some());
    }

    #[test]
    fn test_order_seed_shuffle_is_deterministic_and_preserves_elements() {
        let tests = mk_tests(12);
        let s1 = shuffle_tests_with_seed(&tests, 42);
        let s2 = shuffle_tests_with_seed(&tests, 42);
        let s3 = shuffle_tests_with_seed(&tests, 43);

        assert_eq!(s1, s2);
        assert_ne!(s1, tests);
        assert_ne!(s1, s3);

        let mut sorted1 = s1.clone();
        sorted1.sort();
        let mut sorted_orig = tests.clone();
        sorted_orig.sort();
        assert_eq!(sorted1, sorted_orig);

        // Bisect with test_order_seed uses the shuffled initial_order.
        let cfg = BisectConfig {
            victim: None,
            test_order_seed: Some(42),
            max_runs: 100,
        };
        let p_target = &s1[2].clone();
        let v_target = &s1[9].clone();
        let report = bisect_test_order(&tests, &cfg, |seq| {
            let p = seq.iter().position(|t| t == p_target);
            let v = seq.iter().position(|t| t == v_target);
            let passed = !matches!((p, v), (Some(a), Some(b)) if a < b);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(report.initial_order, s1);
        assert_eq!(report.status, "found_pair");
        assert_eq!(report.polluter.as_deref(), Some(p_target.as_str()));
        assert_eq!(report.victim.as_deref(), Some(v_target.as_str()));
    }

    #[test]
    fn brittle_minimizes_passing_prefix() {
        for victim in [None, Some("t5".to_string())] {
            let report = bisect_test_order(
                &mk_tests(6),
                &BisectConfig {
                    victim,
                    ..Default::default()
                },
                |seq| {
                    Ok(outcome(
                        !seq.iter().any(|t| t == "t5") || seq.iter().any(|t| t == "t2"),
                        seq,
                    ))
                },
            )
            .unwrap();
            assert_eq!(report.dependency_kind, Some(OrderDependencyKind::Brittle));
            assert_eq!(report.state_setters, ["t2"]);
            assert!(report.polluters.is_empty());
        }
    }

    #[test]
    fn harness_error_probe_retries_once_then_returns_inconclusive_without_blaming_polluter() {
        let tests = mk_tests(8);
        let cfg = BisectConfig {
            victim: None,
            test_order_seed: None,
            max_runs: 50,
        };
        let mut bad_prefix_calls = 0usize;

        let report = bisect_test_order(&tests, &cfg, |seq| {
            if seq == ["t0", "t1", "t2", "t3"] {
                bad_prefix_calls += 1;
                return Ok(BisectOutcome {
                    passed: false,
                    outcome_class: Some(OutcomeClass::HarnessError),
                    run_id: Some(format!("run_harness_err_{bad_prefix_calls}")),
                    failure_message: Some("worker died before test".to_string()),
                });
            }
            let p = seq.iter().position(|t| t == "t2");
            let v = seq.iter().position(|t| t == "t6");
            let passed = !matches!((p, v), (Some(a), Some(b)) if a < b);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(bad_prefix_calls, 2);
        assert_eq!(report.status, "inconclusive");
        assert_eq!(report.polluter, None);
        assert!(report.polluters.is_empty());
        assert_eq!(report.victim, None);
        assert!(report.minimal_order.is_empty());
        assert_eq!(report.minimal_failing_run_id, None);
        assert_eq!(
            report.invalid_outcome_class,
            Some(OutcomeClass::HarnessError)
        );
        let run_id = report.invalid_run_id.as_deref().expect("invalid_run_id set");
        assert_eq!(run_id, "run_harness_err_2");
        let msg = report.failure_message.as_deref().expect("failure_message");
        assert!(msg.contains(run_id));
        assert!(msg.contains("harness_error"));
    }

    #[test]
    fn target_not_reached_and_env_and_instrumentation_abort_yield_inconclusive() {
        let tests = mk_tests(6);
        for (idx, cls) in [
            OutcomeClass::TargetNotReached,
            OutcomeClass::EnvironmentFailure,
            OutcomeClass::InstrumentationAbort,
        ]
        .into_iter()
        .enumerate()
        {
            let report = bisect_test_order(&tests, &BisectConfig::default(), |seq| {
                if seq == ["t0"] {
                    return Ok(BisectOutcome {
                        passed: false,
                        outcome_class: Some(cls),
                        run_id: Some(format!("run_bad_{idx}")),
                        failure_message: Some(format!("invalid {cls}")),
                    });
                }
                let p = seq.iter().position(|t| t == "t1");
                let v = seq.iter().position(|t| t == "t4");
                let passed = !matches!((p, v), (Some(a), Some(b)) if a < b);
                Ok(outcome(passed, seq))
            })
            .unwrap();

            assert_eq!(report.status, "inconclusive");
            assert_eq!(report.polluter, None);
            assert!(report.polluters.is_empty());
            assert_eq!(report.victim, None);
            assert!(report.minimal_order.is_empty());
            assert_eq!(report.invalid_outcome_class, Some(cls));
            let rid = report.invalid_run_id.as_deref().expect("invalid_run_id");
            assert_eq!(rid, format!("run_bad_{idx}"));
            let msg = report.failure_message.as_deref().expect("failure_message");
            assert!(msg.contains(rid));
            assert!(msg.contains(cls.as_str()));
        }
    }

    #[test]
    fn transient_harness_error_recovers_on_retry_and_finds_polluter() {
        let tests = mk_tests(8);
        let cfg = BisectConfig {
            victim: None,
            test_order_seed: None,
            max_runs: 50,
        };
        let mut bad_prefix_calls = 0usize;

        let report = bisect_test_order(&tests, &cfg, |seq| {
            if seq == ["t0", "t1", "t2", "t3"] {
                bad_prefix_calls += 1;
                if bad_prefix_calls == 1 {
                    return Ok(BisectOutcome {
                        passed: false,
                        outcome_class: Some(OutcomeClass::HarnessError),
                        run_id: Some("run_transient_err".to_string()),
                        failure_message: Some("transient socket hiccup".to_string()),
                    });
                }
            }
            let p = seq.iter().position(|t| t == "t2");
            let v = seq.iter().position(|t| t == "t6");
            let passed = !matches!((p, v), (Some(a), Some(b)) if a < b);
            Ok(outcome(passed, seq))
        })
        .unwrap();

        assert_eq!(bad_prefix_calls, 2);
        assert_eq!(report.status, "found_pair");
        assert_eq!(report.polluter.as_deref(), Some("t2"));
        assert_eq!(report.victim.as_deref(), Some("t6"));
        assert_eq!(report.invalid_outcome_class, None);
        assert_eq!(report.invalid_run_id, None);
    }

    #[test]
    fn ddmin_does_not_blame_broken_bystander_and_finds_real_polluter() {
        let simulate = |seq: &[String]| -> BisectOutcome {
            let setter_pos = seq.iter().position(|t| t == "T_setter");
            let brittle_pos = seq.iter().position(|t| t == "T_brittle");
            let real_pos = seq.iter().position(|t| t == "P_real");
            let victim_pos = seq.iter().position(|t| t == "T_victim");

            let brittle_failed = matches!(brittle_pos, Some(b) if !matches!(setter_pos, Some(s) if s < b));
            let victim_failed = matches!((real_pos, victim_pos), (Some(p), Some(v)) if p < v);
            let passed = !brittle_failed && !victim_failed;

            BisectOutcome {
                passed,
                outcome_class: Some(if passed {
                    OutcomeClass::TargetPass
                } else {
                    OutcomeClass::TargetFailure
                }),
                run_id: Some(format!("run_{}", seq.join("_"))),
                // Deliberately generic message with NO test names to exercise structural verification.
                failure_message: (!passed).then(|| "AssertionError: test failed".to_string()),
            }
        };

        let orders = [
            vec![
                "P_real".to_string(),
                "T_setter".to_string(),
                "T_brittle".to_string(),
                "T_victim".to_string(),
            ],
            vec![
                "T_setter".to_string(),
                "T_brittle".to_string(),
                "P_real".to_string(),
                "T_victim".to_string(),
            ],
        ];

        for order in &orders {
            for victim in [None, Some("T_victim".to_string())] {
                let cfg = BisectConfig {
                    victim,
                    test_order_seed: None,
                    max_runs: 100,
                };
                let report = bisect_test_order(order, &cfg, |seq| Ok(simulate(seq))).unwrap();
                assert_eq!(report.status, "found_pair", "order={order:?}");
                assert_eq!(
                    report.polluter.as_deref(),
                    Some("P_real"),
                    "must blame P_real, not T_brittle (order={order:?})"
                );
                assert_eq!(report.polluters, vec!["P_real".to_string()]);
                assert_eq!(report.victim.as_deref(), Some("T_victim"));
                assert_eq!(
                    report.minimal_order,
                    vec!["P_real".to_string(), "T_victim".to_string()]
                );
            }
        }

        // Cooperating polluters [P1, P2] bracketing a brittle bystander [T_setter, T_brittle].
        let coop_order: Vec<String> = ["P1", "T_setter", "T_brittle", "P2", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let coop_report = bisect_test_order(&coop_order, &BisectConfig::default(), |seq| {
            let setter_pos = seq.iter().position(|t| t == "T_setter");
            let brittle_pos = seq.iter().position(|t| t == "T_brittle");
            let p1_pos = seq.iter().position(|t| t == "P1");
            let p2_pos = seq.iter().position(|t| t == "P2");
            let victim_pos = seq.iter().position(|t| t == "T_victim");

            let brittle_failed =
                matches!(brittle_pos, Some(b) if !matches!(setter_pos, Some(s) if s < b));
            let victim_failed =
                matches!((p1_pos, p2_pos, victim_pos), (Some(a), Some(b), Some(v)) if a < v && b < v);
            let passed = !brittle_failed && !victim_failed;
            Ok(BisectOutcome {
                passed,
                outcome_class: Some(if passed {
                    OutcomeClass::TargetPass
                } else {
                    OutcomeClass::TargetFailure
                }),
                run_id: Some(format!("run_{}", seq.join("_"))),
                failure_message: (!passed).then(|| "AssertionError: failed".to_string()),
            })
        })
        .unwrap();
        assert_eq!(coop_report.status, "found_minimal_set");
        assert_eq!(
            coop_report.polluters,
            vec!["P1".to_string(), "P2".to_string()]
        );
        assert_eq!(coop_report.victim.as_deref(), Some("T_victim"));
    }

    #[test]
    fn bystander_only_failure_message_attribution_rejects_bystander() {
        let prefix = vec![
            "com.acme.Suite#testBrittle".to_string(),
            "tests/test_app.py::test_other".to_string(),
            "t1".to_string(),
        ];

        // Bystander explicitly named (full or short name) while victim is absent -> true.
        assert!(failure_targets_bystander_only(
            Some("com.acme.Suite#testBrittle failed: NPE"),
            "com.acme.Suite#testVictim",
            &prefix
        ));
        assert!(failure_targets_bystander_only(
            Some("FAILED testBrittle: missing fixture"),
            "com.acme.Suite#testVictim",
            &prefix
        ));
        assert!(failure_targets_bystander_only(
            Some("FAILED test_other - KeyError"),
            "tests/test_app.py::test_victim",
            &prefix
        ));

        // Victim named (full or short name) -> false.
        assert!(!failure_targets_bystander_only(
            Some("com.acme.Suite#testVictim failed: AssertionError"),
            "com.acme.Suite#testVictim",
            &prefix
        ));
        assert!(!failure_targets_bystander_only(
            Some("testBrittle and testVictim both failed"),
            "com.acme.Suite#testVictim",
            &prefix
        ));

        // Substring boundary safety: "t1" must NOT match "t11".
        assert!(!failure_targets_bystander_only(
            Some("failed in t11"),
            "t99",
            &prefix
        ));

        // Generic message without test names -> false.
        assert!(!failure_targets_bystander_only(
            Some("AssertionError: expected 1 got 2"),
            "com.acme.Suite#testVictim",
            &prefix
        ));
    }

    #[test]
    fn bisect_test_order_with_victim_outcomes_gates_on_per_test_attribution() {
        let order: Vec<String> = ["T_setter", "T_brittle", "P_real", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();

        // Mode 1: attribution via `failed_tests`.
        let report_failed_tests =
            bisect_test_order_with_victim_outcomes(&order, &BisectConfig::default(), |seq| {
                let setter_pos = seq.iter().position(|t| t == "T_setter");
                let brittle_pos = seq.iter().position(|t| t == "T_brittle");
                let real_pos = seq.iter().position(|t| t == "P_real");
                let victim_pos = seq.iter().position(|t| t == "T_victim");

                let mut failed_tests = Vec::new();
                if matches!(brittle_pos, Some(b) if !matches!(setter_pos, Some(s) if s < b)) {
                    failed_tests.push("T_brittle".to_string());
                }
                if matches!((real_pos, victim_pos), (Some(p), Some(v)) if p < v) {
                    failed_tests.push("T_victim".to_string());
                }
                let passed = failed_tests.is_empty();
                Ok(VictimBisectOutcome {
                    outcome: outcome(passed, seq),
                    victim_failed: None,
                    passed_tests: Vec::new(),
                    failed_tests,
                })
            })
            .unwrap();
        assert_eq!(report_failed_tests.status, "found_pair");
        assert_eq!(report_failed_tests.polluter.as_deref(), Some("P_real"));
        assert_eq!(report_failed_tests.victim.as_deref(), Some("T_victim"));

        // Mode 2: attribution via explicit `victim_failed: Some(bool)`.
        let report_victim_flag =
            bisect_test_order_with_victim_outcomes(&order, &BisectConfig::default(), |seq| {
                let setter_pos = seq.iter().position(|t| t == "T_setter");
                let brittle_pos = seq.iter().position(|t| t == "T_brittle");
                let real_pos = seq.iter().position(|t| t == "P_real");
                let victim_pos = seq.iter().position(|t| t == "T_victim");

                let brittle_failed =
                    matches!(brittle_pos, Some(b) if !matches!(setter_pos, Some(s) if s < b));
                let victim_failed =
                    matches!((real_pos, victim_pos), (Some(p), Some(v)) if p < v);
                let passed = !brittle_failed && !victim_failed;
                Ok(VictimBisectOutcome {
                    outcome: outcome(passed, seq),
                    victim_failed: Some(victim_failed),
                    passed_tests: Vec::new(),
                    failed_tests: Vec::new(),
                })
            })
            .unwrap();
        assert_eq!(report_victim_flag.status, "found_pair");
        assert_eq!(report_victim_flag.polluter.as_deref(), Some("P_real"));
        assert_eq!(report_victim_flag.victim.as_deref(), Some("T_victim"));

        // Explicit victim where only a bystander fails in full order -> reports all_passed.
        let bystander_only_order: Vec<String> = ["T_brittle", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let report_all_passed = bisect_test_order_with_victim_outcomes(
            &bystander_only_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                let brittle_failed = seq.iter().any(|t| t == "T_brittle");
                Ok(VictimBisectOutcome {
                    outcome: outcome(!brittle_failed, seq),
                    victim_failed: Some(false),
                    passed_tests: Vec::new(),
                    failed_tests: if brittle_failed {
                        vec!["T_brittle".to_string()]
                    } else {
                        Vec::new()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(report_all_passed.status, "all_passed");
        assert_eq!(report_all_passed.polluter, None);
    }

    #[test]
    fn ab_rust_05_explicit_victim_rejects_bystander_and_verifies_prefix_before_found_pair() {
        // 1. Initial full-prefix failure naming only a bystander in failure_message -> all_passed (no found_pair).
        for order in [
            vec!["T_brittle".to_string(), "T_victim".to_string()],
            vec![
                "T_clean".to_string(),
                "T_brittle".to_string(),
                "T_victim".to_string(),
            ],
        ] {
            let report = bisect_test_order(
                &order,
                &BisectConfig {
                    victim: Some("T_victim".to_string()),
                    ..Default::default()
                },
                |seq| {
                    let brittle_failed = seq.iter().any(|t| t == "T_brittle");
                    Ok(BisectOutcome {
                        passed: !brittle_failed,
                        outcome_class: Some(if brittle_failed {
                            OutcomeClass::TargetFailure
                        } else {
                            OutcomeClass::TargetPass
                        }),
                        run_id: Some(format!("run_{}", seq.join("_"))),
                        failure_message: brittle_failed
                            .then(|| "FAILED T_brittle - RuntimeError: broken fixture".to_string()),
                    })
                },
            )
            .unwrap();
            assert_eq!(report.status, "all_passed", "order={order:?}");
            assert_eq!(report.polluter, None);
        }

        // 2. Generic failure message without per-test attribution where prefix fails alone -> inconclusive, never found_pair.
        for order in [
            vec!["T_brittle".to_string(), "T_victim".to_string()],
            vec![
                "T_clean".to_string(),
                "T_brittle".to_string(),
                "T_victim".to_string(),
            ],
        ] {
            let report = bisect_test_order(
                &order,
                &BisectConfig {
                    victim: Some("T_victim".to_string()),
                    ..Default::default()
                },
                |seq| {
                    let brittle_failed = seq.iter().any(|t| t == "T_brittle");
                    Ok(BisectOutcome {
                        passed: !brittle_failed,
                        outcome_class: Some(if brittle_failed {
                            OutcomeClass::TargetFailure
                        } else {
                            OutcomeClass::TargetPass
                        }),
                        run_id: Some(format!("run_{}", seq.join("_"))),
                        failure_message: brittle_failed
                            .then(|| "AssertionError: generic failure".to_string()),
                    })
                },
            )
            .unwrap();
            assert_eq!(report.status, "inconclusive", "order={order:?}");
            assert_eq!(report.polluter, None);
            assert!(report.polluters.is_empty());
            assert!(report.minimal_order.is_empty());
        }

        // 3. Generic failure without attribution where broken bystander precedes real polluter -> finds P_real, not T_brittle.
        let mixed_order: Vec<String> = ["T_brittle", "P_real", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let mixed_report = bisect_test_order(
            &mixed_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                let brittle_failed = seq.iter().any(|t| t == "T_brittle");
                let p = seq.iter().position(|t| t == "P_real");
                let v = seq.iter().position(|t| t == "T_victim");
                let victim_failed = matches!((p, v), (Some(a), Some(b)) if a < b);
                let passed = !brittle_failed && !victim_failed;
                Ok(BisectOutcome {
                    passed,
                    outcome_class: Some(if passed {
                        OutcomeClass::TargetPass
                    } else {
                        OutcomeClass::TargetFailure
                    }),
                    run_id: Some(format!("run_{}", seq.join("_"))),
                    failure_message: (!passed).then(|| "AssertionError: generic".to_string()),
                })
            },
        )
        .unwrap();
        assert_eq!(mixed_report.status, "found_pair");
        assert_eq!(mixed_report.polluter.as_deref(), Some("P_real"));
        assert_eq!(mixed_report.victim.as_deref(), Some("T_victim"));

        // 4. Explicit per-test attribution confirms victim failure even when polluter itself also failed.
        let attributed_order: Vec<String> = ["P_failing", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let attr_report = bisect_test_order_with_victim_outcomes(
            &attributed_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                let p = seq.iter().position(|t| t == "P_failing");
                let v = seq.iter().position(|t| t == "T_victim");
                let p_failed = p.is_some();
                let v_failed = matches!((p, v), (Some(a), Some(b)) if a < b);
                let mut failed_tests = Vec::new();
                if p_failed {
                    failed_tests.push("P_failing".to_string());
                }
                if v_failed {
                    failed_tests.push("T_victim".to_string());
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(failed_tests.is_empty(), seq),
                    victim_failed: None,
                    passed_tests: Vec::new(),
                    failed_tests,
                })
            },
        )
        .unwrap();
        assert_eq!(attr_report.status, "found_pair");
        assert_eq!(attr_report.polluter.as_deref(), Some("P_failing"));

        // 5. Brittle explicit victim where a bystander fails in full order while victim passes via attribution.
        let brittle_order: Vec<String> = ["T_brittle", "T_setter", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let brittle_report = bisect_test_order_with_victim_outcomes(
            &brittle_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                let brittle_failed = seq.iter().any(|t| t == "T_brittle");
                let setter_pos = seq.iter().position(|t| t == "T_setter");
                let victim_pos = seq.iter().position(|t| t == "T_victim");
                let victim_failed =
                    matches!(victim_pos, Some(v) if !matches!(setter_pos, Some(s) if s < v));
                let mut failed_tests = Vec::new();
                if brittle_failed {
                    failed_tests.push("T_brittle".to_string());
                }
                if victim_failed {
                    failed_tests.push("T_victim".to_string());
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(failed_tests.is_empty(), seq),
                    victim_failed: Some(victim_failed),
                    passed_tests: Vec::new(),
                    failed_tests,
                })
            },
        )
        .unwrap();
        assert_eq!(
            brittle_report.dependency_kind,
            Some(OrderDependencyKind::Brittle)
        );
        assert_eq!(brittle_report.state_setters, vec!["T_setter".to_string()]);
    }

    #[test]
    fn ac_rust_01_unknown_victim_attribution_preserves_none_and_guards_brittle_found_pair() {
        // 1. VictimBisectOutcome::victim_reproduced_failure preserves None when victim_failed is None
        //    and another test failed without a recorded outcome for victim.
        let unrecorded_victim = VictimBisectOutcome {
            outcome: outcome(false, &["T_bystander".into(), "T_victim".into()]),
            victim_failed: None,
            passed_tests: Vec::new(),
            failed_tests: vec!["T_bystander".to_string()],
        };
        assert_eq!(unrecorded_victim.victim_reproduced_failure("T_victim"), None);

        let recorded_victim_fail = VictimBisectOutcome {
            outcome: outcome(false, &["T_bystander".into(), "T_victim".into()]),
            victim_failed: None,
            passed_tests: Vec::new(),
            failed_tests: vec!["T_bystander".to_string(), "T_victim".to_string()],
        };
        assert_eq!(
            recorded_victim_fail.victim_reproduced_failure("T_victim"),
            Some(true)
        );

        // 2. Brittle victim where bystander fails and aborts before victim runs (`victim_failed: None`,
        //    `failed_tests: ["T_bystander"]`) must return `inconclusive`, never `found_pair` or `standalone_failure`.
        let masked_brittle_order: Vec<String> = ["T_bystander", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let masked_brittle_report = bisect_test_order_with_victim_outcomes(
            &masked_brittle_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                if seq.iter().any(|t| t == "T_bystander") {
                    return Ok(VictimBisectOutcome {
                        outcome: BisectOutcome {
                            passed: false,
                            outcome_class: Some(OutcomeClass::TargetFailure),
                            run_id: Some(format!("run_{}", seq.join("_"))),
                            failure_message: Some("AssertionError: generic failure".to_string()),
                        },
                        victim_failed: None,
                        passed_tests: Vec::new(),
                        failed_tests: vec!["T_bystander".to_string()],
                    });
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(false, seq),
                    victim_failed: Some(true),
                    passed_tests: Vec::new(),
                    failed_tests: vec!["T_victim".to_string()],
                })
            },
        )
        .unwrap();
        assert_eq!(masked_brittle_report.status, "inconclusive");
        assert_eq!(masked_brittle_report.dependency_kind, None);
        assert!(masked_brittle_report.state_setters.is_empty());

        // 3. Brittle victim with bystander aborting prefix [T_bystander, T_setter, T_victim]:
        //    must reject T_bystander (unknown victim outcome) and find T_setter (`found_pair`) where victim passes.
        let setter_order: Vec<String> = ["T_bystander", "T_setter", "T_victim"]
            .into_iter()
            .map(String::from)
            .collect();
        let setter_report = bisect_test_order_with_victim_outcomes(
            &setter_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                if seq.iter().any(|t| t == "T_bystander") {
                    return Ok(VictimBisectOutcome {
                        outcome: outcome(false, seq),
                        victim_failed: None,
                        passed_tests: Vec::new(),
                        failed_tests: vec!["T_bystander".to_string()],
                    });
                }
                let setter_pos = seq.iter().position(|t| t == "T_setter");
                let victim_pos = seq.iter().position(|t| t == "T_victim");
                let victim_failed =
                    matches!(victim_pos, Some(v) if !matches!(setter_pos, Some(s) if s < v));
                Ok(VictimBisectOutcome {
                    outcome: outcome(!victim_failed, seq),
                    victim_failed: Some(victim_failed),
                    passed_tests: Vec::new(),
                    failed_tests: if victim_failed {
                        vec!["T_victim".to_string()]
                    } else {
                        Vec::new()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(setter_report.status, "found_pair");
        assert_eq!(
            setter_report.dependency_kind,
            Some(OrderDependencyKind::Brittle)
        );
        assert_eq!(setter_report.state_setters, vec!["T_setter".to_string()]);

        // 4. Pollution mode with bystander aborting before victim (`victim_failed: None`,
        //    `failed_tests: ["T_bystander"]`) must not falsely claim `all_passed`.
        let masked_poll_report = bisect_test_order_with_victim_outcomes(
            &masked_brittle_order,
            &BisectConfig {
                victim: Some("T_victim".to_string()),
                ..Default::default()
            },
            |seq| {
                if seq.iter().any(|t| t == "T_bystander") {
                    return Ok(VictimBisectOutcome {
                        outcome: BisectOutcome {
                            passed: false,
                            outcome_class: Some(OutcomeClass::TargetFailure),
                            run_id: Some(format!("run_{}", seq.join("_"))),
                            failure_message: Some("FAILED T_bystander".to_string()),
                        },
                        victim_failed: None,
                        passed_tests: Vec::new(),
                        failed_tests: vec!["T_bystander".to_string()],
                    });
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(true, seq),
                    victim_failed: Some(false),
                    passed_tests: Vec::new(),
                    failed_tests: Vec::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(masked_poll_report.status, "inconclusive");
        assert_eq!(masked_poll_report.polluter, None);
    }

    #[test]
    fn ad_rust_03_auto_victim_discovery_rejects_contradicting_attribution() {
        let order: Vec<String> = ["T_a", "T_b", "T_c"].into_iter().map(String::from).collect();

        // 1. Smallest failing prefix `[T_a, T_b]` positionally implies `T_b`, while `failed_tests`
        //    attributes the failure to `T_a` -> must return `inconclusive`.
        let attr_contradict =
            bisect_test_order_with_victim_outcomes(&order, &BisectConfig::default(), |seq| {
                if seq == ["T_a"] {
                    return Ok(VictimBisectOutcome {
                        outcome: outcome(true, seq),
                        victim_failed: None,
                        passed_tests: Vec::new(),
                        failed_tests: Vec::new(),
                    });
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(false, seq),
                    victim_failed: None,
                    passed_tests: Vec::new(),
                    failed_tests: vec!["T_a".to_string()],
                })
            })
            .unwrap();
        assert_eq!(attr_contradict.status, "inconclusive");
        assert_eq!(attr_contradict.victim, None);
        assert_eq!(attr_contradict.polluter, None);
        assert!(attr_contradict.minimal_order.is_empty());
        assert!(attr_contradict
            .failure_message
            .as_deref()
            .is_some_and(|m| m.contains("T_a") && m.contains("T_b")));

        // 2. Explicit `victim_failed: Some(false)` on `[T_a, T_b]` -> must return `inconclusive`.
        let flag_contradict =
            bisect_test_order_with_victim_outcomes(&order, &BisectConfig::default(), |seq| {
                if seq == ["T_a"] {
                    return Ok(VictimBisectOutcome::from_outcome(outcome(true, seq)));
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(false, seq),
                    victim_failed: Some(false),
                    passed_tests: Vec::new(),
                    failed_tests: Vec::new(),
                })
            })
            .unwrap();
        assert_eq!(flag_contradict.status, "inconclusive");
        assert_eq!(flag_contradict.victim, None);

        // 3. Bystander-only `failure_message` on `[T_a, T_b]` -> must return `inconclusive`.
        let msg_contradict = bisect_test_order(&order, &BisectConfig::default(), |seq| {
            if seq == ["T_a"] {
                return Ok(outcome(true, seq));
            }
            Ok(BisectOutcome {
                passed: false,
                outcome_class: Some(OutcomeClass::TargetFailure),
                run_id: Some(format!("run_{}", seq.join("_"))),
                failure_message: Some("FAILED T_a - assertion failed".to_string()),
            })
        })
        .unwrap();
        assert_eq!(msg_contradict.status, "inconclusive");
        assert_eq!(msg_contradict.victim, None);

        // 4. Confirming attribution (`failed_tests: ["T_c"]` on `[T_a, T_b, T_c]`) succeeds.
        let valid_report =
            bisect_test_order_with_victim_outcomes(&order, &BisectConfig::default(), |seq| {
                let a = seq.iter().position(|t| t == "T_a");
                let c = seq.iter().position(|t| t == "T_c");
                let failed = matches!((a, c), (Some(i), Some(j)) if i < j);
                Ok(VictimBisectOutcome {
                    outcome: outcome(!failed, seq),
                    victim_failed: None,
                    passed_tests: Vec::new(),
                    failed_tests: if failed {
                        vec!["T_c".to_string()]
                    } else {
                        Vec::new()
                    },
                })
            })
            .unwrap();
        assert_eq!(valid_report.status, "found_pair");
        assert_eq!(valid_report.polluter.as_deref(), Some("T_a"));
        assert_eq!(valid_report.victim.as_deref(), Some("T_c"));
    }

    #[test]
    fn ad_rust_05_bisect_preserves_pytest_parametrized_ids_with_parentheses() {
        let case1 = "test_demo.py::test_value[case(1)]";
        let case2 = "test_demo.py::test_value[case(2)]";
        assert!(!test_id_matches(case1, case2));
        assert!(test_id_matches("test_value[case(1)]", case1));
        assert!(!test_id_matches("test_value[case(1)]", case2));
        assert!(test_id_matches("com.example.Suite#testMethod()", "testMethod"));
        assert_eq!(short_test_name("tests/test_demo.py"), None);

        let attr_case1 = VictimBisectOutcome {
            outcome: outcome(false, &[case1.into(), case2.into()]),
            victim_failed: None,
            passed_tests: Vec::new(),
            failed_tests: vec![case1.to_string()],
        };
        assert_eq!(attr_case1.victim_reproduced_failure(case2), None);
        assert_eq!(attr_case1.victim_reproduced_failure(case1), Some(true));

        let order = vec![case1.to_string(), case2.to_string()];
        let report = bisect_test_order_with_victim_outcomes(
            &order,
            &BisectConfig {
                victim: Some(case2.to_string()),
                ..Default::default()
            },
            |seq| {
                let c1_failed = seq.iter().any(|t| t == case1);
                Ok(VictimBisectOutcome {
                    outcome: outcome(!c1_failed, seq),
                    victim_failed: None,
                    passed_tests: Vec::new(),
                    failed_tests: if c1_failed {
                        vec![case1.to_string()]
                    } else {
                        Vec::new()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(report.status, "inconclusive");
        assert_eq!(report.polluter, None);
    }

    #[test]
    fn ae_rust_02_passed_tests_prevents_false_found_pair_on_auto_victim() {
        let passed_victim = VictimBisectOutcome {
            outcome: outcome(false, &["T_a".into(), "T_b".into()]),
            victim_failed: None,
            passed_tests: vec!["T_b".to_string()],
            failed_tests: Vec::new(),
        };
        assert_eq!(passed_victim.victim_reproduced_failure("T_b"), Some(false));
        assert_eq!(passed_victim.victim_reproduced_failure("T_a"), None);

        // Automatic discovery (`victim: None`): `[T_a]` passes, `[T_a, T_b]` fails overall while
        // `passed_tests` explicitly records `T_b` passing -> must return `inconclusive`, never `found_pair`.
        let order: Vec<String> = ["T_a", "T_b", "T_c"].into_iter().map(String::from).collect();
        let report =
            bisect_test_order_with_victim_outcomes(&order, &BisectConfig::default(), |seq| {
                if seq == ["T_a"] {
                    return Ok(VictimBisectOutcome {
                        outcome: outcome(true, seq),
                        victim_failed: None,
                        passed_tests: vec!["T_a".to_string()],
                        failed_tests: Vec::new(),
                    });
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(false, seq),
                    victim_failed: None,
                    passed_tests: vec!["T_a".to_string(), "T_b".to_string()],
                    failed_tests: Vec::new(),
                })
            })
            .unwrap();
        assert_eq!(report.status, "inconclusive");
        assert_eq!(report.victim, None);
        assert_eq!(report.polluter, None);
        assert!(report.minimal_order.is_empty());
    }

    #[test]
    fn ae_rust_03_solo_failure_guard_returns_inconclusive_on_contradicting_attribution() {
        let two_tests: Vec<String> = ["T_a", "T_victim"].into_iter().map(String::from).collect();

        // 1. Explicit victim solo failure contradicted by explicit victim pass (`passed_tests` or
        //    `victim_failed: Some(false)`) or unrelated `failed_tests` -> must return `inconclusive`,
        //    both when prefix is non-empty and when prefix is empty.
        for tests in [two_tests.clone(), vec!["T_victim".to_string()]] {
            for (victim_failed, passed_tests, failed_tests) in [
                (Some(false), Vec::new(), Vec::new()),
                (None, vec!["T_victim".to_string()], Vec::new()),
                (None, Vec::new(), vec!["T_unrelated".to_string()]),
            ] {
                let report = bisect_test_order_with_victim_outcomes(
                    &tests,
                    &BisectConfig {
                        victim: Some("T_victim".to_string()),
                        ..Default::default()
                    },
                    |seq| {
                        if seq == ["T_victim"] {
                            return Ok(VictimBisectOutcome {
                                outcome: outcome(false, seq),
                                victim_failed,
                                passed_tests: passed_tests.clone(),
                                failed_tests: failed_tests.clone(),
                            });
                        }
                        Ok(VictimBisectOutcome::from_outcome(outcome(true, seq)))
                    },
                )
                .unwrap();
                assert_eq!(
                    report.status, "inconclusive",
                    "tests={tests:?}, victim_failed={victim_failed:?}, passed={passed_tests:?}, failed={failed_tests:?}"
                );
                assert_eq!(report.dependency_kind, None);
                assert!(report.state_setters.is_empty());
                assert!(report.minimal_order.is_empty());
            }
        }

        // 2. Auto-discovery passing-suite solo probe: `[T_a, T_victim]` passes, solo `[T_victim]`
        //    fails with contradicting pass/unrelated failure attribution -> must return `inconclusive`.
        for (passed_tests, failed_tests) in [
            (vec!["T_victim".to_string()], Vec::new()),
            (Vec::new(), vec!["T_unrelated".to_string()]),
        ] {
            let report = bisect_test_order_with_victim_outcomes(
                &two_tests,
                &BisectConfig::default(),
                |seq| {
                    if seq == ["T_victim"] {
                        return Ok(VictimBisectOutcome {
                            outcome: outcome(false, seq),
                            victim_failed: None,
                            passed_tests: passed_tests.clone(),
                            failed_tests: failed_tests.clone(),
                        });
                    }
                    Ok(VictimBisectOutcome::from_outcome(outcome(true, seq)))
                },
            )
            .unwrap();
            assert_eq!(report.status, "inconclusive");
            assert_eq!(report.victim, None);
            assert!(report.minimal_order.is_empty());
        }

        // 3. Auto-discovery binary-search solo probe: `[T_a, T_victim]` fails attributing `T_victim`,
        //    `[T_a]` passes, then solo `[T_victim]` fails with contradicting attribution -> must
        //    return `inconclusive`, never `standalone_failure`.
        for (victim_failed, passed_tests, failed_tests) in [
            (Some(false), Vec::new(), Vec::new()),
            (None, vec!["T_victim".to_string()], Vec::new()),
            (None, Vec::new(), vec!["T_unrelated".to_string()]),
        ] {
            let report = bisect_test_order_with_victim_outcomes(
                &two_tests,
                &BisectConfig::default(),
                |seq| {
                    if seq == ["T_a"] {
                        return Ok(VictimBisectOutcome::from_outcome(outcome(true, seq)));
                    }
                    if seq == ["T_victim"] {
                        return Ok(VictimBisectOutcome {
                            outcome: outcome(false, seq),
                            victim_failed,
                            passed_tests: passed_tests.clone(),
                            failed_tests: failed_tests.clone(),
                        });
                    }
                    Ok(VictimBisectOutcome {
                        outcome: outcome(false, seq),
                        victim_failed: None,
                        passed_tests: Vec::new(),
                        failed_tests: vec!["T_victim".to_string()],
                    })
                },
            )
            .unwrap();
            assert_eq!(report.status, "inconclusive");
            assert_eq!(report.victim, None);
            assert!(report.minimal_order.is_empty());
        }

        // 4. Auto-discovery first-test solo probe `[T_a]` contradicted by `passed_tests` -> `inconclusive`.
        let first_pass_report = bisect_test_order_with_victim_outcomes(
            &two_tests,
            &BisectConfig::default(),
            |seq| {
                if seq == ["T_a"] {
                    return Ok(VictimBisectOutcome {
                        outcome: outcome(false, seq),
                        victim_failed: None,
                        passed_tests: vec!["T_a".to_string()],
                        failed_tests: Vec::new(),
                    });
                }
                Ok(VictimBisectOutcome::from_outcome(outcome(false, seq)))
            },
        )
        .unwrap();
        assert_eq!(first_pass_report.status, "inconclusive");
        assert_eq!(first_pass_report.victim, None);
    }

    #[test]
    fn af_rust_03_class_level_victim_partial_method_pass_preserves_none_on_aggregate_failure() {
        let cls = "com.example.ExampleTest";
        let m_pass = "com.example.ExampleTest#alwaysPass";
        let m_fail = "com.example.ExampleTest#alwaysFail";

        // 1. Failing aggregate run with only one passing method of class-level victim `ExampleTest`
        //    must NOT yield `Some(false)`; it preserves `None`.
        let partial_fail = VictimBisectOutcome {
            outcome: outcome(false, &["T_setter".into(), cls.into()]),
            victim_failed: None,
            passed_tests: vec![m_pass.to_string()],
            failed_tests: Vec::new(),
        };
        assert_eq!(partial_fail.victim_reproduced_failure(cls), None);
        assert_eq!(partial_fail.victim_reproduced_failure(m_pass), Some(false));

        // 2. Passing aggregate run with a passing method of `ExampleTest` confirms `Some(false)`.
        let agg_pass = VictimBisectOutcome {
            outcome: outcome(true, &["T_setter".into(), cls.into()]),
            victim_failed: None,
            passed_tests: vec![m_pass.to_string()],
            failed_tests: Vec::new(),
        };
        assert_eq!(agg_pass.victim_reproduced_failure(cls), Some(false));

        // 3. Failing method of `ExampleTest` confirms `Some(true)` even when another method passed.
        let method_fail = VictimBisectOutcome {
            outcome: outcome(false, &["T_setter".into(), cls.into()]),
            victim_failed: None,
            passed_tests: vec![m_pass.to_string()],
            failed_tests: vec![m_fail.to_string()],
        };
        assert_eq!(method_fail.victim_reproduced_failure(cls), Some(true));

        // 4. Brittle mode with class-level victim where `alwaysPass` passes and `alwaysFail` throws
        //    a non-assertion error (no failed_tests entry) must NOT falsely confirm `found_pair`
        //    when a bystander fails alongside it; and when `alwaysFail` fails in `[T_a, cls]`, it
        //    classifies `standalone_failure`, never `found_pair(Brittle)` or `all_passed`.
        let order = vec!["T_a".to_string(), cls.to_string()];
        let standalone_cls = bisect_test_order_with_victim_outcomes(
            &order,
            &BisectConfig {
                victim: Some(cls.to_string()),
                ..Default::default()
            },
            |seq| {
                Ok(VictimBisectOutcome {
                    outcome: outcome(false, seq),
                    victim_failed: None,
                    passed_tests: vec![m_pass.to_string()],
                    failed_tests: Vec::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(standalone_cls.status, "standalone_failure");
        assert_eq!(standalone_cls.dependency_kind, None);

        let masked_brittle = bisect_test_order_with_victim_outcomes(
            &order,
            &BisectConfig {
                victim: Some(cls.to_string()),
                ..Default::default()
            },
            |seq| {
                if seq.iter().any(|t| t == "T_a") {
                    return Ok(VictimBisectOutcome {
                        outcome: outcome(false, seq),
                        victim_failed: None,
                        passed_tests: vec![m_pass.to_string()],
                        failed_tests: vec!["T_a".to_string()],
                    });
                }
                Ok(VictimBisectOutcome {
                    outcome: outcome(false, seq),
                    victim_failed: None,
                    passed_tests: vec![m_pass.to_string()],
                    failed_tests: Vec::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(masked_brittle.status, "inconclusive");
        assert_eq!(masked_brittle.dependency_kind, None);
    }
}
