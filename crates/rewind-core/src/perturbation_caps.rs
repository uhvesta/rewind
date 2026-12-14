//! Runtime capability table for opt-in perturbation flags, plus the seeded
//! timezone/locale chaos selection.
//!
//! A perturbation flag is only honest if the selected runtime actually
//! implements it. Flags a runtime does not implement are rejected up front
//! (or, when they were only switched on implicitly by `--all-deterministic`,
//! dropped) instead of being serialized into a worker config nobody reads.
//!
//! Timezone and locale chaos are chosen here, in Rust, from the run seed, so
//! that `run.json` records the exact zone/locale the worker was launched with
//! and replay/fork reuse the recorded value bit-for-bit.

use crate::prng::SplitMix64;
use crate::schema::{ClockEpoch, PerturbationConfig, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE};
use anyhow::{bail, Result};

/// Zones rotated by `--tz-chaos`. Never contains [`DEFAULT_TIMEZONE`], so every
/// seed perturbs: negative/positive offsets, 30/45-minute offsets, a 30-minute
/// DST shift, the date line, and a DST zone that shares UTC's winter offset.
pub const TZ_CHAOS_PRESETS: &[&str] = &[
    "America/Los_Angeles",
    "Asia/Kolkata",
    "Pacific/Kiritimati",
    "Asia/Kathmandu",
    "Australia/Lord_Howe",
    "Pacific/Pago_Pago",
    "Europe/London",
];

/// Locales rotated by `--locale-chaos` (BCP-47 `lang-COUNTRY`). Never contains
/// [`DEFAULT_LOCALE`]: Turkish dotless/dotted I, decimal comma, narrow no-break
/// space grouping, non-ASCII digits, and CJK formatting.
pub const LOCALE_CHAOS_PRESETS: &[&str] = &["tr-TR", "de-DE", "fr-FR", "ar-EG", "ja-JP"];

const SEED_TZ_CHAOS: u64 = 0x545A_4348_414F_5300;
const SEED_LOCALE_CHAOS: u64 = 0x4C4F_4343_4841_4F53;

/// Zone selected by `--tz-chaos` for `seed`.
pub fn chaos_timezone_for_seed(seed: u64) -> &'static str {
    let mut rng = SplitMix64::new(seed ^ SEED_TZ_CHAOS);
    TZ_CHAOS_PRESETS[rng.next_bound(TZ_CHAOS_PRESETS.len() as u64) as usize]
}

/// Locale selected by `--locale-chaos` for `seed`.
pub fn chaos_locale_for_seed(seed: u64) -> &'static str {
    let mut rng = SplitMix64::new(seed ^ SEED_LOCALE_CHAOS);
    LOCALE_CHAOS_PRESETS[rng.next_bound(LOCALE_CHAOS_PRESETS.len() as u64) as usize]
}

/// Canonical IANA timezone used by the `--clock-epoch dst` preset (matches the
/// fall-back transition at [`crate::bisect_time::clock_epoch_preset_ms`] for [`ClockEpoch::Dst`]).
pub const DST_TIMEZONE: &str = "America/New_York";

/// Effective worker timezone for a run.
///
/// Precedence: an explicitly requested zone (anything other than empty or
/// [`DEFAULT_TIMEZONE`], including a zone recorded by an earlier chaos run that
/// is being replayed or forked) wins; then `--clock-epoch dst`; then
/// `--tz-chaos` when `runtime` implements it; otherwise the default.
pub fn effective_timezone(
    runtime: RuntimeKind,
    seed: u64,
    timezone: &str,
    perturbations: &PerturbationConfig,
) -> String {
    if !timezone.is_empty() && timezone != DEFAULT_TIMEZONE {
        return timezone.to_string();
    }
    if perturbations.clock_epoch == Some(ClockEpoch::Dst) {
        return DST_TIMEZONE.to_string();
    }
    if perturbations.tz_chaos && runtime_implements(Capability::TzChaos, runtime) {
        return chaos_timezone_for_seed(seed).to_string();
    }
    DEFAULT_TIMEZONE.to_string()
}

/// Effective worker locale for a run (same precedence as [`effective_timezone`]).
pub fn effective_locale(
    runtime: RuntimeKind,
    seed: u64,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> String {
    if !locale.is_empty() && locale != DEFAULT_LOCALE {
        return locale.to_string();
    }
    if perturbations.locale_chaos && runtime_implements(Capability::LocaleChaos, runtime) {
        return chaos_locale_for_seed(seed).to_string();
    }
    DEFAULT_LOCALE.to_string()
}

/// Opt-in perturbation flags whose implementation differs per runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Capability {
    TzChaos,
    LocaleChaos,
    FsChaos,
    DnsChaos,
    SqlRowShuffle,
    DetectFsCaseMismatch,
    NetRecord,
    NetReplay,
    CancelChaos,
    CheckObstructionFreedom,
    PropagateChildren,
    FaultSpec,
    QueueDelayMaxMs,
    PortIsolation,
    ExecutorDescriptors,
}

const JVM: &[RuntimeKind] = &[RuntimeKind::Jvm];
const PYTHON: &[RuntimeKind] = &[RuntimeKind::Python];
const BOTH: &[RuntimeKind] = &[RuntimeKind::Jvm, RuntimeKind::Python];
const NONE: &[RuntimeKind] = &[];

/// `(capability, CLI flag, runtimes that implement it, enabled by --all-deterministic)`.
///
/// "Implements" means the flag changes behaviour in that runtime's worker; a
/// shim that exists but has no live call site does not count.
pub const CAPABILITIES: &[(Capability, &str, &[RuntimeKind], bool)] = &[
    (Capability::TzChaos, "--tz-chaos", BOTH, false),
    (Capability::LocaleChaos, "--locale-chaos", BOTH, false),
    (Capability::FsChaos, "--fs-chaos", PYTHON, false),
    (Capability::DnsChaos, "--dns-chaos", PYTHON, false),
    (Capability::SqlRowShuffle, "--sql-row-shuffle", PYTHON, true),
    (Capability::DetectFsCaseMismatch, "--detect-fs-case-mismatch", PYTHON, true),
    (Capability::NetRecord, "--net-record", PYTHON, false),
    (Capability::NetReplay, "--net-replay", PYTHON, false),
    (Capability::CancelChaos, "--cancel-chaos", PYTHON, false),
    (Capability::CheckObstructionFreedom, "--check-obstruction-freedom", NONE, true),
    (Capability::PropagateChildren, "--propagate-children", NONE, false),
    (Capability::FaultSpec, "--fault-spec", JVM, false),
    (Capability::QueueDelayMaxMs, "--queue-delay-max-ms", JVM, false),
    (Capability::PortIsolation, "--port-isolation", JVM, false),
    (Capability::ExecutorDescriptors, "--executor-descriptors", JVM, false),
];

fn entry(cap: Capability) -> &'static (Capability, &'static str, &'static [RuntimeKind], bool) {
    CAPABILITIES
        .iter()
        .find(|(c, ..)| *c == cap)
        .expect("every Capability has a CAPABILITIES row")
}

/// Whether `runtime` implements `cap`.
pub fn runtime_implements(cap: Capability, runtime: RuntimeKind) -> bool {
    entry(cap).2.contains(&runtime)
}

fn is_enabled(p: &PerturbationConfig, cap: Capability) -> bool {
    match cap {
        Capability::TzChaos => p.tz_chaos,
        Capability::LocaleChaos => p.locale_chaos,
        Capability::FsChaos => p.fs_chaos,
        Capability::DnsChaos => p.dns_chaos,
        Capability::SqlRowShuffle => p.sql_row_shuffle,
        Capability::DetectFsCaseMismatch => p.detect_fs_case_mismatch,
        Capability::NetRecord => p.net_record,
        Capability::NetReplay => p.net_replay,
        Capability::CancelChaos => p.cancel_chaos,
        Capability::CheckObstructionFreedom => p.check_obstruction_freedom,
        Capability::PropagateChildren => p.propagate_children,
        Capability::FaultSpec => !p.fault_specs.is_empty(),
        Capability::QueueDelayMaxMs => p.queue_delay_max_ms.is_some(),
        Capability::PortIsolation => false,
        Capability::ExecutorDescriptors => p.executor_descriptors.is_some(),
    }
}

fn disable_cap(p: &mut PerturbationConfig, cap: Capability) {
    match cap {
        Capability::TzChaos => p.tz_chaos = false,
        Capability::LocaleChaos => p.locale_chaos = false,
        Capability::FsChaos => p.fs_chaos = false,
        Capability::DnsChaos => p.dns_chaos = false,
        Capability::SqlRowShuffle => p.sql_row_shuffle = false,
        Capability::DetectFsCaseMismatch => p.detect_fs_case_mismatch = false,
        Capability::NetRecord => p.net_record = false,
        Capability::NetReplay => p.net_replay = false,
        Capability::CancelChaos => p.cancel_chaos = false,
        Capability::CheckObstructionFreedom => p.check_obstruction_freedom = false,
        Capability::PropagateChildren => p.propagate_children = false,
        Capability::FaultSpec => p.fault_specs.clear(),
        Capability::QueueDelayMaxMs => p.queue_delay_max_ms = None,
        Capability::PortIsolation => {}
        Capability::ExecutorDescriptors => p.executor_descriptors = None,
    }
}

/// Capabilities explicitly requested via `perturbations` (plus `port_isolation`).
pub fn requested_perturbations(
    perturbations: &PerturbationConfig,
    port_isolation: bool,
) -> Vec<Capability> {
    CAPABILITIES
        .iter()
        .filter_map(|&(cap, ..)| {
            let active = match cap {
                Capability::PortIsolation => port_isolation,
                _ => is_enabled(perturbations, cap),
            };
            active.then_some(cap)
        })
        .collect()
}

fn runtime_list(runtimes: &[RuntimeKind]) -> String {
    if runtimes.is_empty() {
        return "none yet".to_string();
    }
    runtimes.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

fn collect_rejected(
    perturbations: &mut PerturbationConfig,
    runtime: RuntimeKind,
    all_deterministic: bool,
) -> Vec<String> {
    let mut rejected = Vec::new();
    for &(cap, flag, runtimes, in_all_det) in CAPABILITIES {
        if !is_enabled(perturbations, cap) || runtimes.contains(&runtime) {
            continue;
        }
        if all_deterministic && in_all_det {
            disable_cap(perturbations, cap);
        } else {
            rejected.push(format!(
                "{flag} is not implemented for the {runtime} runtime (implemented for: {})",
                runtime_list(runtimes)
            ));
        }
    }
    rejected
}

/// Reject perturbation flags `runtime` does not implement.
///
/// When `all_deterministic` is set, unsupported flags that `--all-deterministic`
/// itself turns on are dropped instead (it must enable only what the runtime
/// implements). Every other unsupported flag is an error, so a run never
/// reports "passed" for a perturbation it did not apply.
pub fn enforce_runtime_capabilities(
    perturbations: &mut PerturbationConfig,
    runtime: RuntimeKind,
    all_deterministic: bool,
) -> Result<()> {
    let rejected = collect_rejected(perturbations, runtime, all_deterministic);
    if !rejected.is_empty() {
        bail!("{}", rejected.join("; "));
    }
    Ok(())
}

/// Reject perturbation flags `runtime` does not implement, including `--port-isolation`.
pub fn enforce_request_capabilities(
    perturbations: &mut PerturbationConfig,
    port_isolation: bool,
    runtime: RuntimeKind,
    all_deterministic: bool,
) -> Result<()> {
    let mut rejected = collect_rejected(perturbations, runtime, all_deterministic);
    if port_isolation && !runtime_implements(Capability::PortIsolation, runtime) {
        let (_, flag, runtimes, _) = entry(Capability::PortIsolation);
        rejected.push(format!(
            "{flag} is not implemented for the {runtime} runtime (implemented for: {})",
            runtime_list(runtimes)
        ));
    }
    if !rejected.is_empty() {
        bail!("{}", rejected.join("; "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chaos_presets_exclude_defaults_and_mapping_is_pinned() {
        assert!(!TZ_CHAOS_PRESETS.contains(&DEFAULT_TIMEZONE));
        assert!(!LOCALE_CHAOS_PRESETS.contains(&DEFAULT_LOCALE));
        let tz: Vec<&str> = (0..8).map(chaos_timezone_for_seed).collect();
        let loc: Vec<&str> = (0..8).map(chaos_locale_for_seed).collect();
        // Pinned so Python (and stored run.json files) can rely on the mapping.
        assert_eq!(tz, PINNED_TZ);
        assert_eq!(loc, PINNED_LOCALE);
        let all_tz: std::collections::BTreeSet<_> = (0..200).map(chaos_timezone_for_seed).collect();
        let all_loc: std::collections::BTreeSet<_> = (0..200).map(chaos_locale_for_seed).collect();
        assert_eq!(all_tz.len(), TZ_CHAOS_PRESETS.len());
        assert_eq!(all_loc.len(), LOCALE_CHAOS_PRESETS.len());
    }

    const PINNED_TZ: [&str; 8] = [
        "Asia/Kolkata",
        "Europe/London",
        "Asia/Kolkata",
        "Pacific/Pago_Pago",
        "Pacific/Pago_Pago",
        "Europe/London",
        "Australia/Lord_Howe",
        "Asia/Kathmandu",
    ];
    const PINNED_LOCALE: [&str; 8] =
        ["de-DE", "fr-FR", "ar-EG", "ja-JP", "de-DE", "ja-JP", "fr-FR", "de-DE"];

    #[test]
    fn effective_zone_and_locale_follow_seed_only_when_chaos_applies() {
        let mut p = PerturbationConfig::default();
        assert_eq!(effective_timezone(RuntimeKind::Jvm, 3, "", &p), DEFAULT_TIMEZONE);
        assert_eq!(effective_locale(RuntimeKind::Jvm, 3, "", &p), DEFAULT_LOCALE);
        p.tz_chaos = true;
        p.locale_chaos = true;
        for seed in 0..32 {
            assert_eq!(
                effective_timezone(RuntimeKind::Jvm, seed, DEFAULT_TIMEZONE, &p),
                chaos_timezone_for_seed(seed)
            );
            assert_eq!(
                effective_locale(RuntimeKind::Jvm, seed, "", &p),
                chaos_locale_for_seed(seed)
            );
            // Python also implements tz/locale chaos (F-PREEMPT-60).
            assert_eq!(
                effective_timezone(RuntimeKind::Python, seed, "", &p),
                chaos_timezone_for_seed(seed)
            );
            assert_eq!(
                effective_locale(RuntimeKind::Python, seed, "", &p),
                chaos_locale_for_seed(seed)
            );
        }
        // A pinned (or recorded, on replay/fork) zone/locale wins over chaos.
        assert_eq!(effective_timezone(RuntimeKind::Jvm, 5, "Asia/Tokyo", &p), "Asia/Tokyo");
        assert_eq!(effective_locale(RuntimeKind::Jvm, 5, "en-US", &p), "en-US");
        let recorded = chaos_timezone_for_seed(5);
        assert_eq!(effective_timezone(RuntimeKind::Jvm, 6, recorded, &p), recorded);
        // --clock-epoch dst keeps its DST zone.
        p.clock_epoch = Some(ClockEpoch::Dst);
        assert_eq!(effective_timezone(RuntimeKind::Jvm, 5, "", &p), DST_TIMEZONE);
    }

    #[test]
    fn unsupported_flags_are_rejected_with_runtime_list() {
        let mut p = PerturbationConfig {
            cancel_chaos: true,
            ..Default::default()
        };
        let err = enforce_runtime_capabilities(&mut p, RuntimeKind::Jvm, false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--cancel-chaos is not implemented for the jvm runtime (implemented for: python)"
        );
        let mut p = PerturbationConfig {
            tz_chaos: true,
            locale_chaos: true,
            ..Default::default()
        };
        enforce_runtime_capabilities(&mut p, RuntimeKind::Python, false).unwrap();
        assert!(p.tz_chaos && p.locale_chaos);
        enforce_runtime_capabilities(&mut p, RuntimeKind::Jvm, false).unwrap();
        assert!(p.tz_chaos && p.locale_chaos);
        for runtime in [RuntimeKind::Jvm, RuntimeKind::Python] {
            let mut p = PerturbationConfig {
                propagate_children: true,
                ..Default::default()
            };
            let err = enforce_runtime_capabilities(&mut p, runtime, true).unwrap_err();
            assert!(err.to_string().contains("(implemented for: none yet)"), "{err}");
        }
    }

    #[test]
    fn all_deterministic_keeps_only_implemented_flags() {
        let all_det = PerturbationConfig {
            sql_row_shuffle: true,
            detect_fs_case_mismatch: true,
            check_obstruction_freedom: true,
            ..Default::default()
        };
        let mut jvm = all_det.clone();
        enforce_runtime_capabilities(&mut jvm, RuntimeKind::Jvm, true).unwrap();
        assert!(!jvm.sql_row_shuffle && !jvm.detect_fs_case_mismatch && !jvm.check_obstruction_freedom);
        let mut py = all_det.clone();
        enforce_runtime_capabilities(&mut py, RuntimeKind::Python, true).unwrap();
        assert!(py.sql_row_shuffle && py.detect_fs_case_mismatch && !py.check_obstruction_freedom);
        // Without --all-deterministic the same flags are explicit and rejected.
        let mut jvm = all_det;
        assert!(enforce_runtime_capabilities(&mut jvm, RuntimeKind::Jvm, false).is_err());
    }

    #[test]
    fn jvm_boundary_flags_are_accepted_on_jvm_and_rejected_on_python() {
        let fault = crate::fault_spec::parse_inline_fault_rule("http:api.example.com=status:503")
            .expect("parse fault rule");
        let mut p = PerturbationConfig {
            fault_specs: vec![fault],
            queue_delay_max_ms: Some(50),
            executor_descriptors: Some("executors.json".to_string()),
            ..Default::default()
        };

        assert_eq!(
            requested_perturbations(&p, true),
            vec![
                Capability::FaultSpec,
                Capability::QueueDelayMaxMs,
                Capability::PortIsolation,
                Capability::ExecutorDescriptors,
            ]
        );

        enforce_request_capabilities(&mut p, true, RuntimeKind::Jvm, false).unwrap();

        let err = enforce_request_capabilities(&mut p, true, RuntimeKind::Python, false)
            .unwrap_err()
            .to_string();
        for flag in [
            "--fault-spec",
            "--queue-delay-max-ms",
            "--port-isolation",
            "--executor-descriptors",
        ] {
            assert!(
                err.contains(flag),
                "expected {flag} rejection for Python, got: {err}"
            );
        }
    }

    #[test]
    fn requested_perturbations_covers_sql_fs_case_fs_and_dns_chaos() {
        let p = PerturbationConfig {
            sql_row_shuffle: true,
            detect_fs_case_mismatch: true,
            fs_chaos: true,
            dns_chaos: true,
            ..Default::default()
        };
        assert_eq!(
            requested_perturbations(&p, false),
            vec![
                Capability::FsChaos,
                Capability::DnsChaos,
                Capability::SqlRowShuffle,
                Capability::DetectFsCaseMismatch,
            ]
        );
    }
}
