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
    Outcome(BisectOutcome),
    InvalidProbe(BisectOutcome),
    BudgetExhausted,
}

struct Evaluator<F> {
    runner: F,
    max_runs: usize,
    runs_executed: usize,
    cache_hits: usize,
    cache: HashMap<Vec<String>, BisectOutcome>,
    history: Vec<BisectTraceEntry>,
}

impl<F> Evaluator<F>
where
    F: FnMut(&[String]) -> Result<BisectOutcome>,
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

    fn eval(&mut self, seq: &[String]) -> Result<EvalResult> {
        let key = seq.to_vec();
        if let Some(cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            self.history.push(BisectTraceEntry {
                step: self.history.len() + 1,
                tests: key,
                passed: cached.is_valid_pass(),
                cached: true,
                run_id: cached.run_id.clone(),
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
            run_id: outcome.run_id.clone(),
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
                    run_id: retry.run_id.clone(),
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
        invalid: BisectOutcome,
    ) -> BisectReport {
        let cls = invalid.effective_outcome_class();
        let rid = invalid.run_id.as_deref().unwrap_or("none");
        let detail = invalid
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
            invalid_run_id: invalid.run_id,
            failure_message,
            history: self.history,
        }
    }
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
    runner: F,
) -> Result<BisectReport>
where
    F: FnMut(&[String]) -> Result<BisectOutcome>,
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
    let (victim, mut best_prefix, mut best_run_id, mut best_failure_message) =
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
                EvalResult::Outcome(out) if !out.is_valid_pass() => brittle_failure = Some(out),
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
                    out.run_id,
                    out.failure_message,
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
                EvalResult::Outcome(out) if !out.is_valid_pass() && brittle_failure.is_some() => {
                    let failure = brittle_failure.take().unwrap();
                    return Ok(eval.build_report(
                        "standalone_failure",
                        initial_order,
                        solo,
                        None,
                        vec![],
                        Some(explicit_victim.clone()),
                        false,
                        failure.run_id,
                        failure.failure_message,
                    ));
                }
                EvalResult::Outcome(out) if out.is_valid_pass() && brittle_failure.is_none() => {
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
                EvalResult::Outcome(out) => (
                    explicit_victim.clone(),
                    prefix,
                    out.run_id,
                    out.failure_message,
                ),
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
            let mut best_fail_run_id = full_out.run_id;
            let mut best_fail_msg = full_out.failure_message;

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
                        best_fail_run_id,
                        best_fail_msg,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(first_out) if !first_out.is_valid_pass() => {
                    let v = initial_order[0].clone();
                    return Ok(eval.build_report(
                        "standalone_failure",
                        initial_order,
                        vec![v.clone()],
                        None,
                        Vec::new(),
                        Some(v),
                        false,
                        first_out.run_id,
                        first_out.failure_message,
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
                            best_fail_run_id,
                            best_fail_msg,
                        ));
                    }
                    EvalResult::InvalidProbe(bad) => {
                        return Ok(eval.build_inconclusive_report(initial_order, bad));
                    }
                    EvalResult::Outcome(out) if !out.is_valid_pass() => {
                        hi = mid;
                        best_fail_seq = initial_order[..mid].to_vec();
                        best_fail_run_id = out.run_id;
                        best_fail_msg = out.failure_message;
                    }
                    EvalResult::Outcome(_) => {
                        lo = mid;
                    }
                }
            }

            let k = hi - 1;
            let victim = initial_order[k].clone();
            let prefix = initial_order[..k].to_vec();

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
                        best_fail_run_id,
                        best_fail_msg,
                    ));
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(out) if !out.is_valid_pass() => {
                    return Ok(eval.build_report(
                        "standalone_failure",
                        initial_order,
                        solo,
                        None,
                        Vec::new(),
                        Some(victim),
                        false,
                        out.run_id,
                        out.failure_message,
                    ));
                }
                EvalResult::Outcome(_) => {}
            }

            (victim, prefix, best_fail_run_id, best_fail_msg)
        };

    // Zeller & Hildebrandt ddmin over `best_prefix`, always appending `victim`.
    let mut n = 2usize;
    let mut truncated = false;

    'outer: while best_prefix.len() >= 2 {
        let len = best_prefix.len();
        let n_eff = n.min(len);

        for i in 0..n_eff {
            let start = (i * len) / n_eff;
            let end = ((i + 1) * len) / n_eff;
            let chunk = &best_prefix[start..end];
            let cand = with_victim(chunk, &victim);
            match eval.eval(&cand)? {
                EvalResult::BudgetExhausted => {
                    truncated = true;
                    break 'outer;
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(initial_order, bad));
                }
                EvalResult::Outcome(out) if out.is_valid_pass() == brittle_failure.is_some() => {
                    best_prefix = chunk.to_vec();
                    best_run_id = out.run_id;
                    best_failure_message = out.failure_message;
                    n = 2;
                    continue 'outer;
                }
                EvalResult::Outcome(_) => {}
            }
        }

        if n_eff > 2 {
            for i in 0..n_eff {
                let start = (i * len) / n_eff;
                let end = ((i + 1) * len) / n_eff;
                let mut comp = Vec::with_capacity(len - (end - start));
                comp.extend_from_slice(&best_prefix[..start]);
                comp.extend_from_slice(&best_prefix[end..]);
                let cand = with_victim(&comp, &victim);
                match eval.eval(&cand)? {
                    EvalResult::BudgetExhausted => {
                        truncated = true;
                        break 'outer;
                    }
                    EvalResult::InvalidProbe(bad) => {
                        return Ok(eval.build_inconclusive_report(initial_order, bad));
                    }
                    EvalResult::Outcome(out) if out.is_valid_pass() == brittle_failure.is_some() => {
                        best_prefix = comp;
                        best_run_id = out.run_id;
                        best_failure_message = out.failure_message;
                        n = (n_eff - 1).max(2);
                        continue 'outer;
                    }
                    EvalResult::Outcome(_) => {}
                }
            }
        }

        if n_eff >= len {
            break;
        }
        n = (n_eff * 2).min(len);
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
            failure.run_id,
            failure.failure_message,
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
}
