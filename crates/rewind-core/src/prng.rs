/// Salt for scheduler PRNG stream (`"REWINDSC"`).
pub const SCHED_RNG_SALT: u64 = 0x5245_5749_4E44_5343;
/// Salt for user-space PRNG stream (`"REWINDUS"`).
pub const USER_RNG_SALT: u64 = 0x5245_5749_4E44_5553;
/// Salt for Python PYTHONHASHSEED derivation (`"REWINDHS"`).
pub const PYTHONHASHSEED_SALT: u64 = 0x5245_5749_4E44_4853;
/// Salt for deterministic environment scrubbing (`"REWINDEV"`).
pub const SCRUB_ENV_SALT: u64 = 0x5245_5749_4E44_4556;
/// Salt for deterministic test execution order shuffling (`"REWINDTO"`).
pub const TEST_ORDER_SALT: u64 = 0x5245_5749_4E44_544F;

/// Seeded tz/locale chaos selection and the per-runtime perturbation capability table
/// (declared here rather than in lib.rs while lib.rs carries other in-flight module lines).
#[path = "perturbation_caps.rs"]
pub mod perturbation_caps;

/// Bit-exact SplitMix64 PRNG matching Python and Java runtime implementations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub const fn for_scheduler(seed: u64) -> Self {
        Self::new(seed ^ SCHED_RNG_SALT)
    }

    pub const fn for_user(seed: u64) -> Self {
        Self::new(seed ^ USER_RNG_SALT)
    }

    pub fn python_hash_seed(seed: u64) -> u32 {
        let mut rng = Self::new(seed ^ PYTHONHASHSEED_SALT);
        ((rng.next_u64() % 4_294_967_295) + 1) as u32
    }

    pub const fn state(&self) -> u64 {
        self.state
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Unbiased bounded sampling using unsigned modulo threshold rejection.
    pub fn next_bound(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let r = self.next_u64();
            if r >= threshold {
                return r % bound;
            }
        }
    }
}

/// Derive a deterministic exploration seed for deciding-step binary search samples.
pub fn derive_seed(base_seed: u64, step: u64, sample_idx: usize) -> u64 {
    let mut rng = SplitMix64::new(
        base_seed
            ^ step.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (sample_idx as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9),
    );
    rng.next_u64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix64_golden_vectors_seed_42() {
        let mut rng = SplitMix64::new(42);
        let first_five = [
            rng.next_u64(),
            rng.next_u64(),
            rng.next_u64(),
            rng.next_u64(),
            rng.next_u64(),
        ];

        // Exact SplitMix64 outputs for seed = 42
        let expected_five: [u64; 5] = [
            0xBDD7_3226_2FEB_6E95,
            0x28EF_E333_B266_F103,
            0x4752_6757_130F_9F52,
            0x581C_E1FF_0E4A_E394,
            0x09BC_585A_2448_23F2,
        ];
        println!("SplitMix64(42) first 5: {first_five:?}");
        assert_eq!(first_five, expected_five);

        let b3 = rng.next_bound(3);
        let b5 = rng.next_bound(5);
        println!("SplitMix64(42) next_bound(3)={b3}, next_bound(5)={b5}");
        assert_eq!(b3, 0);
        assert_eq!(b5, 0);

        // Edge cases for next_bound
        let mut r0 = SplitMix64::new(42);
        assert_eq!(r0.next_bound(0), 0);
        assert_eq!(r0.next_bound(1), 0);
        assert_eq!(r0.state(), 42); // bound <= 1 must not advance state

        // PYTHONHASHSEED range check
        for seed in [0u64, 1, 42, u64::MAX] {
            let hs = SplitMix64::python_hash_seed(seed);
            assert!((1..=4_294_967_295).contains(&hs));
        }
        assert_eq!(SplitMix64::python_hash_seed(42), 1_167_460_305);
    }
}
