//! Exact Tuscan-square permutation schedule generation and order-dependent
//! flaky test classification via delta debugging (`ddmin`).
//!
//! A Tuscan square of order `n` is an `n × n` array in which each row is a
//! permutation of `0..n` and every ordered pair `(u, v)` with `u != v` appears
//! immediately adjacent (`row[i] == u`, `row[i + 1] == v`) in some row.
//! Because no `3 × 3` or `5 × 5` Tuscan square exists, `generate_tuscan_square`
//! returns the mathematically optimal `n + 1` rows for `n == 3` and `n == 5`,
//! and an exact `n × n` Tuscan square for every other `n >= 1` (using
//! Williams' construction for even `n` and Williams + rainbow Hamiltonian path
//! insertion for odd `n >= 7`, with a safe `n + 1` fallback if a large-`n`
//! search budget is exhausted).

use crate::prng::SplitMix64;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Coverage and permutation-validity report for a candidate Tuscan square.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TuscanCoverageReport {
    pub n: usize,
    pub num_rows: usize,
    pub total_ordered_pairs: usize,
    pub covered_ordered_pairs: usize,
    pub all_rows_valid_permutations: bool,
    pub complete_coverage: bool,
    pub missing_pairs: Vec<(usize, usize)>,
}

/// Generate a Tuscan-like permutation schedule covering 100% of all `n * (n - 1)`
/// ordered adjacent pairs `(u, v)` (`u != v`) on `0..n`.
///
/// - `n == 0`: returns an empty vector.
/// - `n == 1`: returns `[[0]]` (1 row).
/// - Even `n >= 2`: Williams / Walecki zig-zag construction (`n` rows).
/// - `n == 3`: optimal 4-row schedule covering all 6 ordered pairs.
/// - `n == 5`: optimal 6-row schedule covering all 20 ordered pairs.
/// - Odd `n >= 7`: Williams(`n - 1`) + rainbow Hamiltonian path insertion
///   (`n` rows), falling back to filtering `n` from Williams(`n + 1`) (`n + 1`
///   rows) only if the deterministic search budget is exhausted.
pub fn generate_tuscan_square(n: usize) -> Vec<Vec<usize>> {
    match n {
        0 => Vec::new(),
        1 => vec![vec![0]],
        3 => vec![
            vec![0, 1, 2],
            vec![2, 1, 0],
            vec![1, 2, 0],
            vec![0, 2, 1],
        ],
        5 => vec![
            vec![0, 1, 2, 3, 4],
            vec![4, 3, 2, 1, 0],
            vec![0, 2, 4, 1, 3],
            vec![3, 1, 4, 2, 0],
            vec![3, 0, 4, 1, 2],
            vec![4, 0, 3, 2, 1],
        ],
        _ if n % 2 == 0 => williams_even(n),
        _ => generate_odd_tuscan(n),
    }
}

/// Map a Tuscan-square schedule over indices `0..tests.len()` onto concrete
/// test items.
pub fn generate_tuscan_test_orders<T: Clone>(tests: &[T]) -> Vec<Vec<T>> {
    let square = generate_tuscan_square(tests.len());
    square
        .into_iter()
        .map(|row| row.into_iter().map(|idx| tests[idx].clone()).collect())
        .collect()
}

/// Verify that every row in `square` is a valid permutation of `0..n` and
/// compute exact ordered adjacent pair coverage.
pub fn verify_tuscan_coverage(square: &[Vec<usize>], n: usize) -> TuscanCoverageReport {
    let total_ordered_pairs = if n <= 1 { 0 } else { n * (n - 1) };
    let mut all_rows_valid_permutations = true;
    let mut seen_pairs = vec![false; n * n];

    for row in square {
        if row.len() != n {
            all_rows_valid_permutations = false;
        }
        let mut seen_elems = vec![false; n];
        for &elem in row {
            if elem >= n || seen_elems[elem] {
                all_rows_valid_permutations = false;
            } else {
                seen_elems[elem] = true;
            }
        }
        for pair in row.windows(2) {
            let u = pair[0];
            let v = pair[1];
            if u < n && v < n && u != v {
                seen_pairs[u * n + v] = true;
            }
        }
    }

    let mut missing_pairs = Vec::new();
    for u in 0..n {
        for v in 0..n {
            if u != v && !seen_pairs[u * n + v] {
                missing_pairs.push((u, v));
            }
        }
    }

    let covered_ordered_pairs = total_ordered_pairs - missing_pairs.len();
    let complete_coverage = missing_pairs.is_empty();

    TuscanCoverageReport {
        n,
        num_rows: square.len(),
        total_ordered_pairs,
        covered_ordered_pairs,
        all_rows_valid_permutations,
        complete_coverage,
        missing_pairs,
    }
}

/// Williams / Walecki zig-zag construction for even `n >= 2`.
fn williams_even(n: usize) -> Vec<Vec<usize>> {
    let mut rows = Vec::with_capacity(n);
    for r in 0..n {
        let mut row = Vec::with_capacity(n);
        for c in 0..n {
            let v = if c % 2 == 0 {
                (r + c / 2) % n
            } else {
                (r + n - ((c + 1) / 2) % n) % n
            };
            row.push(v);
        }
        rows.push(row);
    }
    rows
}

/// Odd `n >= 7`: Williams(`m = n - 1`) + rainbow Hamiltonian path insertion,
/// with a guaranteed complete-coverage fallback filtering `n` from Williams(`n + 1`).
fn generate_odd_tuscan(n: usize) -> Vec<Vec<usize>> {
    let m = n - 1;
    let mut square = williams_even(m);

    let mut edge_row = vec![vec![usize::MAX; m]; m];
    for (r, row) in square.iter().enumerate() {
        for w in row.windows(2) {
            edge_row[w[0]][w[1]] = r;
        }
    }

    let end_v = square[0][m - 1];
    if let Some(path) = find_rainbow_hamiltonian_path(n, m, end_v, &edge_row) {
        let x = m;
        square[0].push(x);

        for w in path.windows(2) {
            let u = w[0];
            let v = w[1];
            let r = edge_row[u][v];
            let pos = square[r]
                .iter()
                .position(|&elem| elem == u)
                .expect("edge source must exist in its assigned row");
            square[r].insert(pos + 1, x);
        }

        let mut last_row = Vec::with_capacity(n);
        last_row.push(x);
        last_row.extend(path);
        square.push(last_row);
        return square;
    }

    // Guaranteed safe fallback: construct Williams(n + 1) and remove element `n`.
    williams_even(n + 1)
        .into_iter()
        .map(|row| row.into_iter().filter(|&v| v != n).collect())
        .collect()
}

struct RainbowSearchCtx<'a> {
    m: usize,
    edge_row: &'a [Vec<usize>],
    visited_v: Vec<bool>,
    used_row: Vec<bool>,
    path: Vec<usize>,
    rng: SplitMix64,
    steps: usize,
    max_steps: usize,
}

impl<'a> RainbowSearchCtx<'a> {
    fn count_predecessors(&self, v: usize, forbidden_row: usize) -> usize {
        let mut count = 0;
        for u in 0..self.m {
            if u == v || self.visited_v[u] {
                continue;
            }
            let r = self.edge_row[u][v];
            if r != usize::MAX && r != 0 && r != forbidden_row && !self.used_row[r] {
                count += 1;
            }
        }
        count
    }

    fn dfs_backwards(&mut self, pos: usize) -> bool {
        if pos == 0 {
            return true;
        }
        if self.steps >= self.max_steps {
            return false;
        }
        self.steps += 1;

        let curr = self.path[pos];
        let mut candidates: Vec<(usize, u64, usize, usize)> = Vec::new();
        for prev in 0..self.m {
            if prev == curr || self.visited_v[prev] {
                continue;
            }
            let r = self.edge_row[prev][curr];
            if r == usize::MAX || r == 0 || self.used_row[r] {
                continue;
            }
            let deg = self.count_predecessors(prev, r);
            // If `prev` still needs a predecessor (`pos > 1`), prune immediate dead ends.
            if pos > 1 && deg == 0 {
                continue;
            }
            let tie = self.rng.next_u64();
            candidates.push((deg, tie, prev, r));
        }

        candidates.sort_unstable_by_key(|&(deg, tie, _, _)| (deg, tie));

        for (_, _, prev, r) in candidates {
            self.visited_v[prev] = true;
            self.used_row[r] = true;
            self.path[pos - 1] = prev;

            if self.dfs_backwards(pos - 1) {
                return true;
            }

            self.used_row[r] = false;
            self.visited_v[prev] = false;
            if self.steps >= self.max_steps {
                return false;
            }
        }

        false
    }
}

fn find_rainbow_hamiltonian_path(
    n: usize,
    m: usize,
    end_v: usize,
    edge_row: &[Vec<usize>],
) -> Option<Vec<usize>> {
    const MAX_RESTARTS: usize = 64;
    const STEP_BUDGET: usize = 12_000;

    let mut rng = SplitMix64::new((n as u64).wrapping_mul(1_000_003).wrapping_add(7));
    for _ in 0..MAX_RESTARTS {
        let mut ctx = RainbowSearchCtx {
            m,
            edge_row,
            visited_v: vec![false; m],
            used_row: vec![false; m],
            path: vec![0; m],
            rng: rng.clone(),
            steps: 0,
            max_steps: STEP_BUDGET,
        };
        ctx.visited_v[end_v] = true;
        ctx.used_row[0] = true;
        ctx.path[m - 1] = end_v;

        if ctx.dfs_backwards(m - 1) {
            return Some(ctx.path);
        }
        // Advance deterministic seed stream for the next restart.
        let _ = rng.next_u64();
        rng = ctx.rng;
    }

    None
}

/// Order-dependency classification of an individual test.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOrderClass {
    OrderIndependentPass,
    AlwaysFailing,
    Victim,
    Brittle,
}

/// Diagnosis for a `Victim` test: passes in isolation, fails after minimal polluters.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VictimDiagnosis {
    pub victim: String,
    pub minimal_polluters: Vec<String>,
    pub single_cleaners: Vec<String>,
    pub minimal_cleaner_set: Vec<String>,
    pub failing_order_sample: Vec<String>,
}

/// Diagnosis for a `Brittle` test: fails in isolation, passes after minimal state-setters.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrittleDiagnosis {
    pub brittle: String,
    pub minimal_state_setters: Vec<String>,
    pub passing_order_sample: Vec<String>,
}

/// Full order-dependent flaky test classification and delta-debugging report.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderClassificationReport {
    pub total_tests: usize,
    pub tuscan_runs_executed: usize,
    pub oracle_invocations: usize,
    pub classifications: BTreeMap<String, TestOrderClass>,
    pub victims: Vec<VictimDiagnosis>,
    pub brittles: Vec<BrittleDiagnosis>,
    pub polluters: BTreeSet<String>,
    pub cleaners: BTreeSet<String>,
    pub state_setters: BTreeSet<String>,
}

/// Classic Zeller's Delta Debugging (`ddmin`) algorithm.
///
/// Given a candidate slice `candidates` for which `holds(candidates)` is expected
/// to be `true`, returns a **1-minimal** subset `M ⊆ candidates` (preserving
/// relative order) such that `holds(&M)` is `true` and removing any single
/// element from `M` causes `holds` to return `false`.
pub fn ddmin<T: Clone, F>(candidates: &[T], mut holds: F) -> Vec<T>
where
    F: FnMut(&[T]) -> bool,
{
    if candidates.is_empty() || holds(&[]) {
        return Vec::new();
    }
    if candidates.len() == 1 {
        return if holds(candidates) {
            candidates.to_vec()
        } else {
            Vec::new()
        };
    }

    let mut current = candidates.to_vec();
    let mut granularity = 2usize;
    let mut confirmed_holds = false;

    while current.len() >= 2 {
        let len = current.len();
        let mut reduced = false;

        // Phase 1: check each of the `granularity` subsets.
        for i in 0..granularity {
            let start = i * len / granularity;
            let end = (i + 1) * len / granularity;
            let sub = &current[start..end];
            if holds(sub) {
                current = sub.to_vec();
                granularity = 2;
                confirmed_holds = true;
                reduced = true;
                break;
            }
        }
        if reduced {
            continue;
        }

        // Phase 2: check complements (redundant for granularity == 2 since
        // complements equal the two halves already checked in Phase 1).
        if granularity > 2 {
            for i in 0..granularity {
                let start = i * len / granularity;
                let end = (i + 1) * len / granularity;
                let mut comp = Vec::with_capacity(len - (end - start));
                comp.extend_from_slice(&current[..start]);
                comp.extend_from_slice(&current[end..]);
                if holds(&comp) {
                    current = comp;
                    granularity = (granularity - 1).max(2);
                    confirmed_holds = true;
                    reduced = true;
                    break;
                }
            }
            if reduced {
                continue;
            }
        }

        if granularity < len {
            granularity = (granularity * 2).min(len);
        } else {
            break;
        }
    }

    if confirmed_holds || holds(&current) {
        current
    } else {
        Vec::new()
    }
}

struct OracleCounter<'a, F> {
    run_order: &'a mut F,
    invocations: usize,
}

impl<'a, F> OracleCounter<'a, F>
where
    F: FnMut(&[String]) -> BTreeMap<String, bool>,
{
    fn run(&mut self, order: &[String]) -> BTreeMap<String, bool> {
        self.invocations += 1;
        (self.run_order)(order)
    }

    fn run_prefix_with_target(&mut self, prefix: &[String], target: &str) -> bool {
        let mut order = Vec::with_capacity(prefix.len() + 1);
        order.extend_from_slice(prefix);
        order.push(target.to_owned());
        let res = self.run(&order);
        *res.get(target).unwrap_or(&false)
    }
}

/// Classify a suite of tests into `OrderIndependentPass`, `AlwaysFailing`,
/// `Victim` (with minimal polluters and cleaners), and `Brittle` (with minimal
/// state-setters) using Tuscan-square schedules and `ddmin`.
pub fn classify_order_dependent_tests<F>(
    tests: &[String],
    mut run_order: F,
) -> OrderClassificationReport
where
    F: FnMut(&[String]) -> BTreeMap<String, bool>,
{
    let mut oracle = OracleCounter {
        run_order: &mut run_order,
        invocations: 0,
    };

    // 1. Isolation baseline.
    let mut isolated_pass: BTreeMap<String, bool> = BTreeMap::new();
    for t in tests {
        let res = oracle.run(std::slice::from_ref(t));
        let passed = *res.get(t).unwrap_or(&false);
        isolated_pass.insert(t.clone(), passed);
    }

    // 2. Tuscan-square exploration.
    let tuscan_orders = generate_tuscan_test_orders(tests);
    let tuscan_runs_executed = tuscan_orders.len();

    let mut first_fail: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut first_pass: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();

    for order in &tuscan_orders {
        let res = oracle.run(order);
        for (idx, t) in order.iter().enumerate() {
            let passed = *res.get(t).unwrap_or(&false);
            if !passed {
                first_fail
                    .entry(t.clone())
                    .or_insert_with(|| (order.clone(), order[..idx].to_vec()));
            } else {
                first_pass
                    .entry(t.clone())
                    .or_insert_with(|| (order.clone(), order[..idx].to_vec()));
            }
        }
    }

    // 3. Classify each test and delta-debug minimal witnesses.
    let mut report = OrderClassificationReport {
        total_tests: tests.len(),
        tuscan_runs_executed,
        ..OrderClassificationReport::default()
    };

    for t in tests {
        let passed_alone = *isolated_pass.get(t).unwrap_or(&false);
        if passed_alone {
            if let Some((failing_order_sample, prefix)) = first_fail.get(t) {
                report.classifications.insert(t.clone(), TestOrderClass::Victim);

                let minimal_polluters = ddmin(prefix, |sub| !oracle.run_prefix_with_target(sub, t));
                for p in &minimal_polluters {
                    report.polluters.insert(p.clone());
                }

                // Cleaner search: first check every single candidate not in polluters and != t.
                let mut single_cleaners = Vec::new();
                for c in tests {
                    if c == t || minimal_polluters.contains(c) {
                        continue;
                    }
                    let mut seq = Vec::with_capacity(minimal_polluters.len() + 2);
                    seq.extend_from_slice(&minimal_polluters);
                    seq.push(c.clone());
                    seq.push(t.clone());
                    let res = oracle.run(&seq);
                    if *res.get(t).unwrap_or(&false) {
                        single_cleaners.push(c.clone());
                        report.cleaners.insert(c.clone());
                    }
                }

                let minimal_cleaner_set = if !single_cleaners.is_empty() {
                    vec![single_cleaners[0].clone()]
                } else {
                    let rem: Vec<String> = tests
                        .iter()
                        .filter(|c| *c != t && !minimal_polluters.contains(c))
                        .cloned()
                        .collect();
                    let mut full_seq =
                        Vec::with_capacity(minimal_polluters.len() + rem.len() + 1);
                    full_seq.extend_from_slice(&minimal_polluters);
                    full_seq.extend_from_slice(&rem);
                    full_seq.push(t.clone());
                    let full_res = oracle.run(&full_seq);
                    if *full_res.get(t).unwrap_or(&false) {
                        let min_set = ddmin(&rem, |sub| {
                            let mut seq =
                                Vec::with_capacity(minimal_polluters.len() + sub.len() + 1);
                            seq.extend_from_slice(&minimal_polluters);
                            seq.extend_from_slice(sub);
                            seq.push(t.clone());
                            let res = oracle.run(&seq);
                            *res.get(t).unwrap_or(&false)
                        });
                        for c in &min_set {
                            report.cleaners.insert(c.clone());
                        }
                        min_set
                    } else {
                        Vec::new()
                    }
                };

                report.victims.push(VictimDiagnosis {
                    victim: t.clone(),
                    minimal_polluters,
                    single_cleaners,
                    minimal_cleaner_set,
                    failing_order_sample: failing_order_sample.clone(),
                });
            } else {
                report
                    .classifications
                    .insert(t.clone(), TestOrderClass::OrderIndependentPass);
            }
        } else if let Some((passing_order_sample, prefix)) = first_pass.get(t) {
            report.classifications.insert(t.clone(), TestOrderClass::Brittle);

            let minimal_state_setters =
                ddmin(prefix, |sub| oracle.run_prefix_with_target(sub, t));
            for s in &minimal_state_setters {
                report.state_setters.insert(s.clone());
            }

            report.brittles.push(BrittleDiagnosis {
                brittle: t.clone(),
                minimal_state_setters,
                passing_order_sample: passing_order_sample.clone(),
            });
        } else {
            report
                .classifications
                .insert(t.clone(), TestOrderClass::AlwaysFailing);
        }
    }

    report.oracle_invocations = oracle.invocations;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuscan_square_100_percent_ordered_pair_coverage_for_required_sizes() {
        let sizes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 15, 16, 20];
        for n in sizes {
            let square = generate_tuscan_square(n);
            let report = verify_tuscan_coverage(&square, n);
            assert!(
                report.all_rows_valid_permutations,
                "invalid permutation for n={n}: {report:?}"
            );
            assert!(
                report.complete_coverage,
                "incomplete coverage for n={n}: {report:?}"
            );
            assert!(
                report.missing_pairs.is_empty(),
                "missing pairs for n={n}: {:?}",
                report.missing_pairs
            );
            let expected_rows = if n == 3 || n == 5 { n + 1 } else { n };
            assert_eq!(square.len(), expected_rows, "row count mismatch for n={n}");
        }

        let items = vec!["a", "b", "c", "d"];
        let orders = generate_tuscan_test_orders(&items);
        assert_eq!(orders.len(), 4);
        for row in &orders {
            assert_eq!(row.len(), 4);
        }
    }

    #[test]
    fn tuscan_square_edge_case_zero() {
        let sq = generate_tuscan_square(0);
        assert!(sq.is_empty());
        let report = verify_tuscan_coverage(&sq, 0);
        assert!(report.all_rows_valid_permutations);
        assert!(report.complete_coverage);
        assert_eq!(report.total_ordered_pairs, 0);
        assert!(generate_tuscan_test_orders::<usize>(&[]).is_empty());
    }

    #[test]
    fn ddmin_finds_exact_minimal_subset() {
        // Single culprit out of 10 elements.
        let candidates: Vec<usize> = (0..10).collect();
        let min_single = ddmin(&candidates, |sub| sub.contains(&7));
        assert_eq!(min_single, vec![7]);

        // 2-element interacting culprit pair out of 12 elements.
        let candidates_12: Vec<usize> = (0..12).collect();
        let min_pair = ddmin(&candidates_12, |sub| sub.contains(&3) && sub.contains(&9));
        assert_eq!(min_pair, vec![3, 9]);

        // Empty-holds case returns empty.
        let min_empty = ddmin(&candidates, |_| true);
        assert!(min_empty.is_empty());

        // Single-element edge cases.
        assert_eq!(ddmin(&[42], |sub| sub == [42]), vec![42]);
        assert!(ddmin(&[42], |_| false).is_empty());
    }

    #[test]
    fn classifier_identifies_victim_polluter_cleaner_brittle_state_setter_and_always_failing() {
        let tests: Vec<String> = vec![
            "t_clean_1",
            "t_clean_2",
            "t_polluter",
            "t_cleaner",
            "t_victim",
            "t_setter",
            "t_brittle",
            "t_broken",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let report = classify_order_dependent_tests(&tests, |order| {
            let mut dirty = false;
            let mut initialized = false;
            let mut out = BTreeMap::new();
            for name in order {
                let passed = match name.as_str() {
                    "t_clean_1" | "t_clean_2" => true,
                    "t_polluter" => {
                        dirty = true;
                        true
                    }
                    "t_cleaner" => {
                        dirty = false;
                        true
                    }
                    "t_victim" => !dirty,
                    "t_setter" => {
                        initialized = true;
                        true
                    }
                    "t_brittle" => initialized,
                    "t_broken" => false,
                    other => panic!("unexpected test {other}"),
                };
                out.insert(name.clone(), passed);
            }
            out
        });

        assert_eq!(report.total_tests, 8);
        assert_eq!(report.tuscan_runs_executed, 8);
        assert_eq!(
            report.classifications.get("t_victim"),
            Some(&TestOrderClass::Victim)
        );
        assert_eq!(
            report.classifications.get("t_brittle"),
            Some(&TestOrderClass::Brittle)
        );
        assert_eq!(
            report.classifications.get("t_broken"),
            Some(&TestOrderClass::AlwaysFailing)
        );
        for ok in ["t_clean_1", "t_clean_2", "t_polluter", "t_cleaner", "t_setter"] {
            assert_eq!(
                report.classifications.get(ok),
                Some(&TestOrderClass::OrderIndependentPass),
                "{ok} should be OrderIndependentPass"
            );
        }

        assert_eq!(report.victims.len(), 1);
        let vd = &report.victims[0];
        assert_eq!(vd.victim, "t_victim");
        assert_eq!(vd.minimal_polluters, vec!["t_polluter".to_string()]);
        assert!(vd.single_cleaners.contains(&"t_cleaner".to_string()));
        assert_eq!(vd.minimal_cleaner_set, vec!["t_cleaner".to_string()]);

        assert_eq!(report.brittles.len(), 1);
        let bd = &report.brittles[0];
        assert_eq!(bd.brittle, "t_brittle");
        assert_eq!(bd.minimal_state_setters, vec!["t_setter".to_string()]);

        assert!(report.polluters.contains("t_polluter"));
        assert!(report.cleaners.contains("t_cleaner"));
        assert!(report.state_setters.contains("t_setter"));
    }

    #[test]
    fn classifier_identifies_two_polluter_minimal_set_and_zero_fp_on_clean_suite() {
        // Subtest A: Victim fails ONLY when BOTH p1 and p2 ran before it.
        let tests_a: Vec<String> = vec![
            "t_a", "p1", "t_b", "t_c", "p2", "t_d", "t_victim", "t_e",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let report_a = classify_order_dependent_tests(&tests_a, |order| {
            let mut s1 = false;
            let mut s2 = false;
            let mut out = BTreeMap::new();
            for name in order {
                let passed = match name.as_str() {
                    "p1" => {
                        s1 = true;
                        true
                    }
                    "p2" => {
                        s2 = true;
                        true
                    }
                    "t_victim" => !(s1 && s2),
                    _ => true,
                };
                out.insert(name.clone(), passed);
            }
            out
        });

        assert_eq!(
            report_a.classifications.get("t_victim"),
            Some(&TestOrderClass::Victim)
        );
        assert_eq!(report_a.victims.len(), 1);
        let min_p = &report_a.victims[0].minimal_polluters;
        assert_eq!(min_p.len(), 2);
        let p_set: BTreeSet<String> = min_p.iter().cloned().collect();
        assert_eq!(
            p_set,
            BTreeSet::from(["p1".to_string(), "p2".to_string()])
        );

        // Subtest B: Completely order-independent passing suite of 6 tests -> zero false positives.
        let tests_b: Vec<String> = (1..=6).map(|i| format!("clean_{i}")).collect();
        let report_b = classify_order_dependent_tests(&tests_b, |order| {
            order.iter().map(|t| (t.clone(), true)).collect()
        });

        assert!(report_b.victims.is_empty());
        assert!(report_b.brittles.is_empty());
        assert!(report_b.polluters.is_empty());
        assert!(report_b.cleaners.is_empty());
        assert!(report_b.state_setters.is_empty());
        for t in &tests_b {
            assert_eq!(
                report_b.classifications.get(t),
                Some(&TestOrderClass::OrderIndependentPass)
            );
        }
    }
}
