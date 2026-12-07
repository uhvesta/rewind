use crate::prng::SplitMix64;
use std::cmp::Reverse;
use std::collections::BTreeMap;

/// Reference implementation of the `random` thread scheduler.
#[derive(Clone, Debug)]
pub struct RandomScheduler {
    sched_rng: SplitMix64,
}

impl RandomScheduler {
    pub fn new(seed: u64) -> Self {
        Self {
            sched_rng: SplitMix64::for_scheduler(seed),
        }
    }

    /// Choose the next runnable thread ID.
    /// Does not advance `sched_rng` when `runnable.len() == 1`.
    pub fn choose(&mut self, runnable: &[u32]) -> Option<u32> {
        if runnable.is_empty() {
            return None;
        }
        let mut sorted = runnable.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.len() == 1 {
            return Some(sorted[0]);
        }
        let idx = self.sched_rng.next_bound(sorted.len() as u64) as usize;
        Some(sorted[idx])
    }
}

/// Reference implementation of the PCT (`depth >= 1`, default 3) scheduler.
#[derive(Clone, Debug)]
pub struct PctScheduler {
    sched_rng: SplitMix64,
    depth: u32,
    max_steps: u64,
    base_step: u64,
    initialized: bool,
    priorities: BTreeMap<u32, (i64, u64)>,
    change_points: Vec<u64>,
    cp_cursor: usize,
    lowest_band: i64,
}

impl PctScheduler {
    pub fn new(seed: u64, depth: u32, max_steps: u64) -> Self {
        Self::new_with_base_step(seed, depth, max_steps, 0)
    }

    pub fn new_for_fork(seed: u64, depth: u32, max_steps: u64, fork_from_step: u64) -> Self {
        Self::new_with_base_step(seed, depth, max_steps, fork_from_step)
    }

    fn new_with_base_step(seed: u64, depth: u32, max_steps: u64, base_step: u64) -> Self {
        Self {
            sched_rng: SplitMix64::for_scheduler(seed),
            depth: depth.max(1),
            max_steps: max_steps.max(1),
            base_step,
            initialized: false,
            priorities: BTreeMap::new(),
            change_points: Vec::new(),
            cp_cursor: 0,
            lowest_band: 0,
        }
    }

    pub fn on_thread_create(&mut self, tid: u32) {
        self.priorities
            .entry(tid)
            .or_insert_with(|| (0, self.sched_rng.next_u64()));
    }

    pub fn change_points(&self) -> &[u64] {
        &self.change_points
    }

    pub fn priority_of(&self, tid: u32) -> Option<(i64, u64)> {
        self.priorities.get(&tid).copied()
    }

    fn ensure_initialized(&mut self, sorted_runnable: &[u32]) {
        for &tid in sorted_runnable {
            self.on_thread_create(tid);
        }
        if self.initialized {
            return;
        }
        let horizons = [64u64, 256, 1024, 4096, self.max_steps.min(16_384)];
        let h_idx = self.sched_rng.next_bound(5) as usize;
        let h = self.max_steps.min(horizons[h_idx]).max(4);

        let num_cps = self.depth.saturating_sub(1) as usize;
        self.change_points.clear();
        self.change_points.reserve(num_cps);
        for _ in 0..num_cps {
            let cp = self.base_step + 1 + self.sched_rng.next_bound(h);
            self.change_points.push(cp);
        }
        self.change_points.sort_unstable();
        self.cp_cursor = 0;
        self.lowest_band = 0;
        self.initialized = true;
    }

    /// Perform scheduling decision at `step` (1-indexed) over `runnable` thread IDs.
    pub fn choose(&mut self, step: u64, runnable: &[u32]) -> Option<u32> {
        if runnable.is_empty() {
            return None;
        }
        let mut sorted = runnable.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        self.ensure_initialized(&sorted);

        while self.cp_cursor < self.change_points.len()
            && self.change_points[self.cp_cursor] <= step
        {
            if let Some(top_tid) = self.max_priority_tid(&sorted) {
                self.lowest_band -= 1;
                self.priorities.insert(top_tid, (self.lowest_band, 0));
            }
            self.cp_cursor += 1;
        }

        self.max_priority_tid(&sorted)
    }

    fn max_priority_tid(&self, sorted_runnable: &[u32]) -> Option<u32> {
        sorted_runnable
            .iter()
            .copied()
            .max_by_key(|&tid| {
                let prio = self.priorities.get(&tid).copied().unwrap_or((0, 0));
                (prio, Reverse(tid))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_scheduler_skips_rng_when_single_runnable() {
        let mut s1 = RandomScheduler::new(42);
        let mut s2 = RandomScheduler::new(42);

        assert_eq!(s1.choose(&[0]), Some(0));
        assert_eq!(s1.choose(&[0]), Some(0));
        // Since s1 only had 1 runnable thread, RNG state didn't advance.
        assert_eq!(s1.choose(&[0, 1]), s2.choose(&[0, 1]));
    }

    #[test]
    fn pct_scheduler_initializes_and_lowers_priority_at_change_points() {
        let mut pct = PctScheduler::new(42, 3, 100_000);
        pct.on_thread_create(0);
        pct.on_thread_create(1);
        pct.on_thread_create(2);

        let first = pct.choose(1, &[0, 1, 2]).unwrap();
        assert_eq!(pct.change_points().len(), 2);
        let cps = pct.change_points().to_vec();
        assert!(cps[0] <= cps[1]);

        let mut chosen_after_cp = first;
        for step in 2..=cps[0] + 1 {
            chosen_after_cp = pct.choose(step, &[0, 1, 2]).unwrap();
        }
        // After passing the first change point, the initially top thread drops to band -1,
        // unless both change points landed on the exact same step and lowered two threads.
        let p_first = pct.priority_of(first).unwrap();
        assert!(p_first.0 < 0);
        if cps[0] < cps[1] {
            assert_ne!(chosen_after_cp, first);
        }
    }

    #[test]
    fn pct_fork_offsets_change_points_by_base_step() {
        let mut pct = PctScheduler::new_for_fork(99, 3, 1000, 50);
        pct.on_thread_create(0);
        pct.on_thread_create(1);
        let _ = pct.choose(51, &[0, 1]);
        assert_eq!(pct.change_points().len(), 2);
        for &cp in pct.change_points() {
            assert!(cp >= 51);
        }
    }
}
