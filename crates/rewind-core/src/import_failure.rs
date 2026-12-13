//! Zero-install CI log & JUnit XML importer (`rewind import-failure`) that synthesizes a
//! [`CapsuleV2`], [`ExpectedSignature`], optional [`FaultSpecV1`], and recommended CLI flags
//! directly from raw CI logs, stack traces, or JUnit XML reports.

use crate::capsule_v2::{
    CapsuleV2, EntropyHeader, EnvFileTable, FailureAnchor, FlakeAxis, WireDirection, WireFrame,
    WireProtocol,
};
use crate::fault_spec::{
    FaultAction, FaultBoundary, FaultRule, FaultSpecV1, FAULT_SPEC_SCHEMA_VERSION,
};
use crate::schema::ExpectedSignature;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

const DEFAULT_TIMEOUT_DELAY_MS: u64 = 5_000;
const MAX_STACK_CONTAINS: usize = 3;
const MAX_ASSERTION_LEN: usize = 240;

const SOURCE_FILE_EXTENSIONS: &[&str] = &[
    "java", "kt", "kts", "scala", "groovy", "py", "rs", "js", "jsx", "ts", "tsx", "go", "c",
    "cc", "cpp", "h", "hpp", "cs", "rb", "php", "swift",
];

const BOILERPLATE_FRAME_PREFIXES: &[&str] = &[
    "java.lang.",
    "java.base/",
    "java.util.concurrent.",
    "sun.reflect.",
    "jdk.internal.",
    "org.junit.",
    "junit.framework.",
    "org.gradle.",
    "worker.org.gradle.",
    "org.apache.maven.surefire.",
    "io.grpc.stub.",
    "io.grpc.internal.",
    "io.grpc.Status",
    "okhttp3.internal.",
    "pytest",
    "_pytest",
    "pluggy.",
];

/// Detected CI log or failure report format.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiLogFormat {
    GithubActions,
    Jenkins,
    GradleEnterprise,
    JunitXml,
    PytestTraceback,
    JavaStackTrace,
    Generic,
}

impl CiLogFormat {
    /// Canonical `snake_case` identifier for this format.
    pub fn as_str(self) -> &'static str {
        match self {
            CiLogFormat::GithubActions => "github_actions",
            CiLogFormat::Jenkins => "jenkins",
            CiLogFormat::GradleEnterprise => "gradle_enterprise",
            CiLogFormat::JunitXml => "junit_xml",
            CiLogFormat::PytestTraceback => "pytest_traceback",
            CiLogFormat::JavaStackTrace => "java_stack_trace",
            CiLogFormat::Generic => "generic",
        }
    }
}

impl fmt::Display for CiLogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure bundle synthesized from a CI log or JUnit XML `<testcase>` failure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedFailure {
    pub detected_format: CiLogFormat,
    pub capsule: CapsuleV2,
    pub expected_signature: ExpectedSignature,
    pub fault_spec: Option<FaultSpecV1>,
    pub recommended_flags: Vec<String>,
    pub inferred_axis: Option<FlakeAxis>,
    pub summary: String,
}

/// Detect the CI log or structured report format from raw text.
pub fn detect_ci_log_format(raw: &str) -> CiLogFormat {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return CiLogFormat::Generic;
    }

    if (trimmed.starts_with('<'))
        && (trimmed.contains("<testsuite")
            || trimmed.contains("<testsuites")
            || trimmed.contains("<testcase"))
    {
        return CiLogFormat::JunitXml;
    }

    if raw.contains("::error")
        || raw.contains("::warning")
        || raw.contains("##[error]")
        || raw.contains("##[group]")
        || raw.contains("##[endgroup]")
        || raw.lines().any(has_gha_iso_timestamp_prefix)
    {
        return CiLogFormat::GithubActions;
    }

    if raw.contains("Started by user")
        || raw.contains("[Pipeline]")
        || (raw.contains("Build step '") && raw.contains("marked build as failure"))
        || raw.contains("Finished: FAILURE")
        || raw.lines().any(has_jenkins_bracket_timestamp)
    {
        return CiLogFormat::Jenkins;
    }

    if raw.contains("Publishing build scan")
        || raw.contains("Publishing a build scan")
        || raw.contains("gradle.com/s/")
        || raw.contains("develocity.")
        || raw.lines().any(is_gradle_task_failed_line)
    {
        return CiLogFormat::GradleEnterprise;
    }

    if raw.contains("=== FAILURES ===")
        || raw.contains("=== ERRORS ===")
        || raw.lines().any(is_pytest_failed_summary_line)
        || raw.lines().any(|l| l.trim_start().starts_with("E       "))
        || (raw.contains("Traceback (most recent call last):") && raw.contains(".py\", line "))
    {
        return CiLogFormat::PytestTraceback;
    }

    if raw.contains("\tat ")
        || raw.contains("Caused by:")
        || raw.lines().any(|l| parse_jvm_stack_frame(l.trim()).is_some())
    {
        return CiLogFormat::JavaStackTrace;
    }

    CiLogFormat::Generic
}

/// Import a failure directly from a raw CI log, stack trace, or traceback string.
pub fn import_from_log(raw_log: &str) -> Result<ImportedFailure> {
    if raw_log.trim().is_empty() {
        bail!("cannot import failure from empty log");
    }

    let detected_format = detect_ci_log_format(raw_log);
    if detected_format == CiLogFormat::JunitXml {
        let mut items = import_from_junit_xml(raw_log)?;
        if let Some(first) = items.drain(..).next() {
            return Ok(first);
        }
        bail!("JUnit XML report contained no failing or errored testcases");
    }

    let normalized_lines = normalize_log_lines(raw_log);
    Ok(analyze_lines(
        detected_format,
        &normalized_lines,
        None,
        Vec::new(),
    ))
}

/// Parse a JUnit XML report and produce one [`ImportedFailure`] per failing or errored `<testcase>`.
///
/// Preceding non-skipped `<testcase>` names in the same `<testsuite>` are recorded into
/// `capsule.env_file_table.worker_prefix_tests` so order-pollution replay works immediately.
pub fn import_from_junit_xml(xml: &str) -> Result<Vec<ImportedFailure>> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        bail!("cannot import failure from empty JUnit XML");
    }
    if !trimmed.contains("<testsuite")
        && !trimmed.contains("<testsuites")
        && !trimmed.contains("<testcase")
    {
        bail!("input does not appear to be JUnit XML (missing <testsuite> or <testcase>)");
    }

    let parsed = parse_junit_xml_suites(trimmed)?;
    let mut failures = Vec::new();

    for suite in parsed {
        let mut prefix_tests: Vec<String> = Vec::new();
        for tc in suite.testcases {
            let full_name = format_junit_test_id(&tc.classname, &tc.name);

            if let Some(fail) = tc.failure {
                let mut combined_lines = Vec::new();
                if let Some(body) = fail.body.as_deref() {
                    for line in normalize_log_lines(body) {
                        combined_lines.push(line);
                    }
                }
                if combined_lines.is_empty() {
                    let fallback = match (fail.exc_type.as_deref(), fail.message.as_deref()) {
                        (Some(t), Some(m)) if !t.is_empty() && !m.is_empty() => format!("{t}: {m}"),
                        (Some(t), _) if !t.is_empty() => t.to_string(),
                        (_, Some(m)) if !m.is_empty() => m.to_string(),
                        _ => "Test failed".to_string(),
                    };
                    combined_lines.push(fallback);
                }

                let override_ctx = JunitFailureOverride {
                    target_id: full_name.clone(),
                    outer_type: fail.exc_type,
                    outer_message: fail.message,
                    sys_props: suite.sys_props.clone(),
                };

                let imported = analyze_lines(
                    CiLogFormat::JunitXml,
                    &combined_lines,
                    Some(override_ctx),
                    prefix_tests.clone(),
                );
                failures.push(imported);
            }

            if !tc.skipped {
                prefix_tests.push(full_name);
            }
        }
    }

    Ok(failures)
}

/// Read a failure log or JUnit XML file from disk and import failure records.
pub fn import_from_file(path: &Path) -> Result<Vec<ImportedFailure>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read failure report {}", path.display()))?;
    let trimmed = raw.trim_start_matches('\u{feff}').trim_start();
    let is_xml_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"));

    if is_xml_ext || trimmed.starts_with('<') {
        import_from_junit_xml(&raw)
    } else {
        Ok(vec![import_from_log(&raw)?])
    }
}

// ---------------------------------------------------------------------------
// CI timestamp & prefix stripping
// ---------------------------------------------------------------------------

fn has_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Check for `YYYY-MM-DDTHH:MM:SS(.digits)?Z` at the start of a line (GitHub Actions format).
fn parse_iso_z_timestamp_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    // Minimum: "2026-01-01T00:00:00Z" = 20 chars
    if bytes.len() < 20 {
        return None;
    }
    if !(has_digits(s.get(0..4)?)
        && bytes[4] == b'-'
        && has_digits(s.get(5..7)?)
        && bytes[7] == b'-'
        && has_digits(s.get(8..10)?)
        && (bytes[10] == b'T' || bytes[10] == b't')
        && has_digits(s.get(11..13)?)
        && bytes[13] == b':'
        && has_digits(s.get(14..16)?)
        && bytes[16] == b':'
        && has_digits(s.get(17..19)?))
    {
        return None;
    }

    let mut idx = 19;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let frac_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return None;
        }
    }
    if bytes.get(idx) != Some(&b'Z') {
        return None;
    }
    idx += 1;
    if idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
        return None;
    }
    Some(s[idx..].trim_start_matches([' ', '\t']))
}

fn has_gha_iso_timestamp_prefix(line: &str) -> bool {
    parse_iso_z_timestamp_prefix(line).is_some()
}

/// Check for Jenkins bracketed timestamp `[2026-12-13T04:51:11.123Z] ` or `[04:51:11] `.
fn strip_jenkins_bracket_timestamp(s: &str) -> Option<&str> {
    if !s.starts_with('[') {
        return None;
    }
    let close = s.find(']')?;
    let inner = &s[1..close];
    let looks_like_ts = (inner.len() >= 8
        && has_digits(inner.get(0..2).unwrap_or(""))
        && inner.as_bytes().get(2) == Some(&b':')
        && has_digits(inner.get(3..5).unwrap_or(""))
        && inner.as_bytes().get(5) == Some(&b':'))
        || (inner.len() >= 19
            && has_digits(inner.get(0..4).unwrap_or(""))
            && inner.as_bytes().get(4) == Some(&b'-')
            && (inner.contains('T') || inner.contains(' ')));
    if !looks_like_ts {
        return None;
    }
    Some(s[close + 1..].trim_start_matches([' ', '\t']))
}

fn has_jenkins_bracket_timestamp(line: &str) -> bool {
    strip_jenkins_bracket_timestamp(line).is_some()
}

fn strip_hms_timestamp_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() < 9 {
        return None;
    }
    if !(has_digits(s.get(0..2)?)
        && bytes[2] == b':'
        && has_digits(s.get(3..5)?)
        && bytes[5] == b':'
        && has_digits(s.get(6..8)?))
    {
        return None;
    }
    let mut idx = 8;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            return None;
        }
    }
    if idx < bytes.len() && bytes[idx] == b' ' {
        Some(s[idx + 1..].trim_start_matches([' ', '\t']))
    } else {
        None
    }
}

fn strip_ansi_sequences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_ci_line_prefix(raw_line: &str) -> String {
    let no_ansi = strip_ansi_sequences(raw_line.trim_end_matches('\r'));
    let mut cur = no_ansi.as_str();

    if let Some(rest) = parse_iso_z_timestamp_prefix(cur) {
        cur = rest;
    } else if let Some(rest) = strip_jenkins_bracket_timestamp(cur) {
        cur = rest;
    } else if let Some(rest) = strip_hms_timestamp_prefix(cur) {
        cur = rest;
    }

    for marker in [
        "##[error]",
        "##[warning]",
        "##[notice]",
        "##[debug]",
        "##[group]",
        "##[endgroup]",
    ] {
        if let Some(rest) = cur.strip_prefix(marker) {
            cur = rest.trim_start();
            break;
        }
    }

    if (cur.starts_with("::error") || cur.starts_with("::warning") || cur.starts_with("::notice"))
        && cur[2..].contains("::")
    {
        if let Some(pos) = cur[2..].find("::") {
            cur = cur[2 + pos + 2..].trim_start();
        }
    }

    cur.to_string()
}

fn normalize_log_lines(raw: &str) -> Vec<String> {
    raw.lines().map(strip_ci_line_prefix).collect()
}

fn is_gradle_task_failed_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("> Task :") && t.ends_with("FAILED")
}

fn is_pytest_failed_summary_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("FAILED ") && t.contains("::")
}

// ---------------------------------------------------------------------------
// Core log analysis & CapsuleV2 / FaultSpecV1 synthesis
// ---------------------------------------------------------------------------

struct JunitFailureOverride {
    target_id: String,
    outer_type: Option<String>,
    outer_message: Option<String>,
    sys_props: BTreeMap<String, String>,
}

fn analyze_lines(
    detected_format: CiLogFormat,
    lines: &[String],
    junit_override: Option<JunitFailureOverride>,
    worker_prefix_tests: Vec<String>,
) -> ImportedFailure {
    let mut env_vars = BTreeMap::new();
    let scrubber = crate::bazel_wrap::SecretScrubber::from_ambient_env();
    let mut sys_props: BTreeMap<String, String> = junit_override
        .as_ref()
        .map(|o| {
            o.sys_props
                .iter()
                .map(|(k, v)| (k.clone(), scrub_prop_value(&scrubber, k, v)))
                .collect()
        })
        .unwrap_or_default();

    let mut python_hash_seed: Option<u32> = None;
    let mut salt32l: Option<i64> = None;
    let mut timezone = "UTC".to_string();
    let mut locale = "ROOT".to_string();

    extract_env_and_sys_props(
        lines,
        &mut env_vars,
        &mut sys_props,
        &mut python_hash_seed,
        &mut salt32l,
        &mut timezone,
        &mut locale,
    );

    if let Some(tz) = sys_props.get("user.timezone").filter(|v| !v.is_empty()) {
        timezone = tz.clone();
    }

    let stack_frames = extract_stack_frames(lines);

    let (mut exception_class, mut message, assertion_hints) = extract_root_cause(lines);
    if let Some(ref ov) = junit_override {
        if exception_class.is_empty() {
            if let Some(t) = ov.outer_type.as_deref().filter(|s| !s.trim().is_empty()) {
                exception_class = t.trim().to_string();
            }
        }
        if message.is_empty() {
            if let Some(m) = ov.outer_message.as_deref().filter(|s| !s.trim().is_empty()) {
                message = m.trim().to_string();
            }
        }
    }
    message = scrub_token_patterns(&scrubber.scrub(&message));

    let target_id = if let Some(ref ov) = junit_override {
        ov.target_id.clone()
    } else {
        extract_target_id(lines, &stack_frames)
    };

    let master_entropy_seed = derive_master_seed(&target_id, &exception_class);

    let full_text = lines.join("\n");
    let synthesis = synthesize_fault_and_axis(
        &full_text,
        lines,
        &exception_class,
        &message,
        python_hash_seed,
        &worker_prefix_tests,
    );

    let mut assertion_contains: Vec<String> = Vec::new();
    if let Some(ref ov) = junit_override {
        if let Some(outer_msg) = ov.outer_message.as_deref() {
            let scrubbed_outer = scrub_token_patterns(&scrubber.scrub(outer_msg));
            push_unique_nonempty(&mut assertion_contains, &truncate_msg(&scrubbed_outer));
        }
    }
    if !message.is_empty() {
        push_unique_nonempty(&mut assertion_contains, &truncate_msg(&message));
    }
    for hint in assertion_hints {
        let scrubbed_hint = scrub_token_patterns(&scrubber.scrub(&hint));
        push_unique_nonempty(&mut assertion_contains, &truncate_msg(&scrubbed_hint));
    }

    let stack_contains = select_stack_contains(&stack_frames);

    let expected_signature = ExpectedSignature {
        stack_contains,
        assertion_contains,
        rpc_status: synthesis.rpc_status,
        rpc_method: synthesis.rpc_method,
        exception_type: if exception_class.is_empty() {
            None
        } else {
            Some(exception_class.clone())
        },
    };

    let capsule = CapsuleV2 {
        sync_ring: Vec::new(),
        entropy_header: EntropyHeader {
            master_entropy_seed,
            salt32l,
            python_hash_seed,
            virtual_clock_epoch_ns: 0,
            timezone,
            locale,
        },
        clock_rng_entries: Vec::new(),
        wire_frames: synthesis.wire_frames,
        env_file_table: EnvFileTable {
            env_vars,
            sys_props,
            workspace_files_read: Vec::new(),
            worker_prefix_tests,
        },
        failure_anchor: FailureAnchor {
            target_id: target_id.clone(),
            exception_class: exception_class.clone(),
            message: message.clone(),
            stack_frames,
            frozen_before_teardown: false,
            sampled_threads: Vec::new(),
        },
        site_table: BTreeMap::new(),
    };

    let summary = build_summary(detected_format, &target_id, &exception_class, &message);

    ImportedFailure {
        detected_format,
        capsule,
        expected_signature,
        fault_spec: synthesis.fault_spec,
        recommended_flags: synthesis.recommended_flags,
        inferred_axis: synthesis.inferred_axis,
        summary,
    }
}

fn push_unique_nonempty(vec: &mut Vec<String>, val: &str) {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return;
    }
    if !vec.iter().any(|existing| existing == trimmed) {
        vec.push(trimmed.to_string());
    }
}

fn truncate_msg(s: &str) -> String {
    let first_line = s.lines().next().unwrap_or(s).trim();
    if first_line.len() <= MAX_ASSERTION_LEN {
        return first_line.to_string();
    }
    let mut end = MAX_ASSERTION_LEN;
    while end > 0 && !first_line.is_char_boundary(end) {
        end -= 1;
    }
    first_line[..end].to_string()
}

fn build_summary(
    format: CiLogFormat,
    target_id: &str,
    exception_class: &str,
    message: &str,
) -> String {
    let mut out = format!("[{format}] {target_id}");
    if !exception_class.is_empty() {
        out.push_str(&format!(": {exception_class}"));
    }
    let short_msg = truncate_msg(message);
    if !short_msg.is_empty() {
        out.push_str(&format!(" ({short_msg})"));
    }
    out
}

/// Deterministic 64-bit FNV-1a + SplitMix64 seed from `(target_id, exception_class)`.
fn derive_master_seed(target_id: &str, exception_class: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in target_id.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(0x0100_0000_01b3);
    for &b in exception_class.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    // SplitMix64 avalanche
    let mut z = hash.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

// ---------------------------------------------------------------------------
// Environment variables & JVM system properties extraction
// ---------------------------------------------------------------------------

fn scrub_token_patterns(input: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("github_pat_", 12),
        ("ghp_", 12),
        ("gho_", 12),
        ("AKIA", 12),
        ("ASIA", 12),
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut matched = None;
        for &(prefix, min_tail) in PREFIXES {
            if input[i..].starts_with(prefix) {
                let tail_start = i + prefix.len();
                let mut end = tail_start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end - tail_start >= min_tail {
                    matched = Some(end);
                    break;
                }
            }
        }
        if let Some(end) = matched {
            out.push_str(crate::bazel_wrap::REDACTED);
            i = end;
        } else {
            let ch = input[i..].chars().next().expect("valid utf-8 boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_prop_value(scrubber: &crate::bazel_wrap::SecretScrubber, key: &str, val: &str) -> String {
    if crate::bazel_wrap::is_sensitive_name(key) {
        crate::bazel_wrap::REDACTED.to_string()
    } else {
        scrub_token_patterns(&scrubber.scrub(val))
    }
}

fn extract_env_and_sys_props(
    lines: &[String],
    env_vars: &mut BTreeMap<String, String>,
    sys_props: &mut BTreeMap<String, String>,
    python_hash_seed: &mut Option<u32>,
    salt32l: &mut Option<i64>,
    timezone: &mut String,
    locale: &mut String,
) {
    let scrubber = crate::bazel_wrap::SecretScrubber::from_ambient_env();
    for line in lines {
        for raw_tok in line.split_whitespace() {
            let tok = raw_tok.trim_matches(|c: char| matches!(c, '\'' | '"' | ',' | ';' | ')'));
            if let Some(prop) = tok.strip_prefix("-D") {
                if let Some((k, v)) = prop.split_once('=') {
                    let key = k.trim();
                    let val = v.trim();
                    if !key.is_empty() {
                        let scrubbed_val = scrub_prop_value(&scrubber, key, val);
                        sys_props.insert(key.to_string(), scrubbed_val.clone());
                        if key == "user.timezone" && !scrubbed_val.is_empty() {
                            *timezone = scrubbed_val;
                        } else if key == "user.language" && !scrubbed_val.is_empty() {
                            *locale = scrubbed_val;
                        }
                    }
                }
            }
        }

        if let Some(val) = extract_key_val_from_line(line, "PYTHONHASHSEED") {
            if let Ok(seed) = val.parse::<u32>() {
                *python_hash_seed = Some(seed);
                env_vars.insert("PYTHONHASHSEED".to_string(), val);
            }
        }
        if let Some(val) = extract_key_val_from_line(line, "REWIND_SALT32L")
            .or_else(|| extract_key_val_from_line(line, "SALT32L"))
        {
            if let Ok(v) = val.parse::<i64>() {
                *salt32l = Some(v);
                env_vars.insert("SALT32L".to_string(), val);
            }
        }
        if let Some(val) = extract_key_val_from_line(line, "TZ") {
            if !val.is_empty() {
                let scrubbed = scrub_token_patterns(&scrubber.scrub(&val));
                env_vars.insert("TZ".to_string(), scrubbed.clone());
                if timezone == "UTC" {
                    *timezone = scrubbed;
                }
            }
        }
        for key in ["LC_ALL", "LANG"] {
            if let Some(val) = extract_key_val_from_line(line, key) {
                if !val.is_empty() {
                    let scrubbed = scrub_token_patterns(&scrubber.scrub(&val));
                    env_vars.insert(key.to_string(), scrubbed.clone());
                    if locale == "ROOT" {
                        *locale = scrubbed;
                    }
                }
            }
        }
    }
}

fn extract_key_val_from_line(line: &str, key: &str) -> Option<String> {
    for sep in ['=', ':'] {
        let mut search_from = 0;
        while let Some(rel) = line[search_from..].find(key) {
            let pos = search_from + rel;
            let prev_ok = pos == 0
                || !line[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let after_key = &line[pos + key.len()..];
            if prev_ok {
                let after_ws = after_key.trim_start();
                if let Some(rest) = after_ws.strip_prefix(sep) {
                    let val_raw = rest.trim_start();
                    let val = val_raw
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches(|c: char| matches!(c, '\'' | '"' | ',' | ';'));
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
            search_from = pos + key.len();
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Target ID extraction
// ---------------------------------------------------------------------------

fn extract_target_id(lines: &[String], stack_frames: &[String]) -> String {
    // 1. Gradle test failure line: `com.foo.BarTest > testBaz() FAILED`
    for line in lines {
        if let Some(target) = parse_gradle_test_failed_line(line) {
            return target;
        }
    }

    // 2. Pytest summary line: `FAILED path/test_x.py::TestY::test_z - ...`
    for line in lines {
        if let Some(target) = parse_pytest_failed_line(line) {
            return target;
        }
    }

    // 3. Gradle task failure line: `> Task :module:test FAILED`
    for line in lines {
        let t = line.trim();
        if t.starts_with("> Task :") && t.ends_with("FAILED") {
            let rest = t.trim_start_matches("> Task ").trim_end_matches("FAILED").trim();
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }

    // 4. Top test frame from stack_frames (prefer frames mentioning Test/Spec/Suite/test_)
    if let Some(test_frame) = stack_frames.iter().find(|f| {
        let lower = f.to_ascii_lowercase();
        (lower.contains("test") || lower.contains("spec")) && !is_boilerplate_frame(f)
    }) {
        return frame_to_target_id(test_frame);
    }

    // 5. Any non-boilerplate top stack frame
    if let Some(frame) = stack_frames.iter().find(|f| !is_boilerplate_frame(f)) {
        return frame_to_target_id(frame);
    }

    if let Some(frame) = stack_frames.first() {
        return frame_to_target_id(frame);
    }

    "unknown_target".to_string()
}

fn parse_gradle_test_failed_line(line: &str) -> Option<String> {
    let t = line.trim();
    let without_failed = t.strip_suffix("FAILED")?.trim_end();
    let (lhs, rhs) = without_failed.split_once(" > ")?;
    let cls = lhs.trim();
    let method_raw = rhs.trim();
    if cls.is_empty()
        || method_raw.is_empty()
        || cls.starts_with("Task :")
        || cls.contains(' ')
    {
        return None;
    }
    let method = method_raw.strip_suffix("()").unwrap_or(method_raw);
    Some(format!("{cls}#{method}"))
}

fn parse_pytest_failed_line(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = t.strip_prefix("FAILED ")?;
    let node_id = rest
        .split(" - ")
        .next()
        .unwrap_or(rest)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim();
    if node_id.contains("::") {
        Some(node_id.to_string())
    } else {
        None
    }
}

fn frame_to_target_id(frame: &str) -> String {
    // Java/Kotlin/Scala: `pkg.Cls.method(File.java:42)` -> `pkg.Cls#method`
    if let Some(paren) = frame.find('(') {
        let prefix = frame[..paren].trim();
        let clean = prefix
            .split_once("//")
            .map(|(_, after)| after)
            .unwrap_or(prefix);
        if let Some((cls, method)) = clean.rsplit_once('.') {
            return format!("{cls}#{method}");
        }
        return clean.to_string();
    }
    // Python: `tests/test_x.py:42 in test_y` -> `tests/test_x.py::test_y`
    if let Some((file_part, fn_part)) = frame.split_once(" in ") {
        let file = file_part.split(':').next().unwrap_or(file_part).trim();
        let func = fn_part.trim();
        if !file.is_empty() && !func.is_empty() {
            return format!("{file}::{func}");
        }
    }
    frame.to_string()
}

fn format_junit_test_id(classname: &str, name: &str) -> String {
    let cls = classname.trim();
    let raw_name = name.trim();
    let method = raw_name.strip_suffix("()").unwrap_or(raw_name);
    if cls.is_empty() {
        method.to_string()
    } else if method.is_empty() {
        cls.to_string()
    } else {
        format!("{cls}#{method}")
    }
}

// ---------------------------------------------------------------------------
// Stack frame extraction
// ---------------------------------------------------------------------------

fn extract_stack_frames(lines: &[String]) -> Vec<String> {
    let mut frames = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if let Some(jvm) = parse_jvm_stack_frame(trimmed) {
            push_unique_nonempty(&mut frames, &jvm);
            continue;
        }
        if let Some(py) = parse_python_traceback_frame(trimmed) {
            push_unique_nonempty(&mut frames, &py);
            continue;
        }
        if let Some(pytest_short) = parse_pytest_short_frame(trimmed) {
            push_unique_nonempty(&mut frames, &pytest_short);
        }
    }
    frames
}

fn parse_jvm_stack_frame(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("at ")?.trim_start();
    let open = rest.find('(')?;
    let close = rest[open..].find(')')? + open;
    let method_part = &rest[..open];
    let loc_part = &rest[open + 1..close];
    if method_part.is_empty() || method_part.contains(' ') {
        return None;
    }
    let valid_loc = loc_part == "Unknown Source"
        || loc_part == "Native Method"
        || loc_part.contains(':');
    if !valid_loc {
        return None;
    }
    let clean_method = method_part
        .split_once("//")
        .map(|(_, after)| after)
        .unwrap_or(method_part);
    Some(format!("{clean_method}({loc_part})"))
}

fn parse_python_traceback_frame(trimmed: &str) -> Option<String> {
    // Pattern: `File "path/to/file.py", line 42, in func_name`
    let after_file = trimmed.strip_prefix("File \"")?;
    let quote_end = after_file.find('"')?;
    let file_path = &after_file[..quote_end];
    let rest = after_file[quote_end + 1..].trim_start_matches([',', ' ']);
    let after_line = rest.strip_prefix("line ")?;
    let digits_len = after_line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let line_no = &after_line[..digits_len];
    let tail = after_line[digits_len..].trim_start_matches([',', ' ']);
    if let Some(func) = tail.strip_prefix("in ") {
        Some(format!("{file_path}:{line_no} in {}", func.trim()))
    } else {
        Some(format!("{file_path}:{line_no}"))
    }
}

fn parse_pytest_short_frame(trimmed: &str) -> Option<String> {
    // Pattern: `/path/file.py:42: in func_name` or `tests/test_x.py:42:`
    let py_idx = trimmed.find(".py:")?;
    let file_part = &trimmed[..py_idx + 3];
    if file_part.contains(' ') || file_part.starts_with("E ") {
        return None;
    }
    let after_colon = &trimmed[py_idx + 4..];
    let digits_len = after_colon.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let line_no = &after_colon[..digits_len];
    let rest = after_colon[digits_len..].trim();
    let tail = rest.strip_prefix(':').unwrap_or(rest).trim();
    if let Some(func) = tail.strip_prefix("in ") {
        Some(format!("{file_part}:{line_no} in {}", func.trim()))
    } else {
        Some(format!("{file_part}:{line_no}"))
    }
}

fn is_boilerplate_frame(frame: &str) -> bool {
    BOILERPLATE_FRAME_PREFIXES
        .iter()
        .any(|p| frame.contains(p))
}

fn select_stack_contains(stack_frames: &[String]) -> Vec<String> {
    let mut selected: Vec<String> = stack_frames
        .iter()
        .filter(|f| !is_boilerplate_frame(f))
        .take(MAX_STACK_CONTAINS)
        .cloned()
        .collect();
    if selected.is_empty() {
        selected = stack_frames.iter().take(MAX_STACK_CONTAINS).cloned().collect();
    }
    selected
}

// ---------------------------------------------------------------------------
// Root-cause exception & message extraction (Java Caused by: / Kotlin / Scala / Python)
// ---------------------------------------------------------------------------

fn extract_root_cause(lines: &[String]) -> (String, String, Vec<String>) {
    let mut primary_jvm: Option<(String, String)> = None;
    let mut last_caused_by: Option<(String, String)> = None;
    let mut python_exc: Option<(String, String)> = None;
    let mut pytest_e_lines: Vec<String> = Vec::new();

    let mut in_python_traceback = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed == "Traceback (most recent call last):" {
            in_python_traceback = true;
            continue;
        }

        // Pytest `E   ...` lines
        if let Some(e_body) = trimmed.strip_prefix("E   ") {
            let e_trimmed = e_body.trim();
            if !e_trimmed.is_empty() {
                pytest_e_lines.push(e_trimmed.to_string());
                if let Some((cls, msg)) = parse_python_exception_header(e_trimmed) {
                    python_exc = Some((cls, msg));
                }
            }
            continue;
        }

        // Java/Kotlin/Scala `Caused by: ...`
        if let Some(after_caused) = trimmed.strip_prefix("Caused by:") {
            if let Some((cls, msg)) = parse_jvm_exception_header(after_caused.trim(), false) {
                last_caused_by = Some((cls, msg));
            }
            continue;
        }

        // Other JVM exception header lines
        if primary_jvm.is_none() {
            let (candidate, had_wrapper) = strip_jvm_exception_wrappers(trimmed);
            if let Some((cls, msg)) = parse_jvm_exception_header(candidate, !had_wrapper) {
                primary_jvm = Some((cls, msg));
                continue;
            }
        }

        // Standard Python traceback final exception line (unindented after File/code lines)
        if in_python_traceback
            && !line.starts_with(' ')
            && !line.starts_with('\t')
            && !trimmed.starts_with("File \"")
        {
            if let Some((cls, msg)) = parse_python_exception_header(trimmed) {
                python_exc = Some((cls, msg));
                in_python_traceback = false;
            }
        }
    }

    // Prefer innermost `Caused by:`, then primary JVM exception, then Python exception
    if let Some((cls, msg)) = last_caused_by {
        return (cls, msg, pytest_e_lines);
    }
    if let Some((cls, msg)) = primary_jvm {
        return (cls, msg, pytest_e_lines);
    }
    if let Some((cls, msg)) = python_exc {
        return (cls, msg, pytest_e_lines);
    }

    // Fallback: pytest summary line `FAILED path::test - Exc: msg`
    for line in lines {
        let t = line.trim_start();
        if t.starts_with("FAILED ") && t.contains(" - ") {
            if let Some((_, rhs)) = t.split_once(" - ") {
                if let Some((cls, msg)) = parse_python_exception_header(rhs.trim()) {
                    return (cls, msg, pytest_e_lines);
                }
                return (String::new(), rhs.trim().to_string(), pytest_e_lines);
            }
        }
    }

    let fallback_msg = pytest_e_lines
        .first()
        .cloned()
        .or_else(|| {
            lines
                .iter()
                .map(|l| l.trim())
                .find(|l| !l.is_empty() && !l.starts_with('>'))
                .map(ToString::to_string)
        })
        .unwrap_or_default();

    (String::new(), fallback_msg, pytest_e_lines)
}

fn strip_jvm_exception_wrappers(trimmed: &str) -> (&str, bool) {
    let mut s = trimmed;
    let mut had_wrapper = false;
    if let Some(rest) = s.strip_prefix("> ") {
        s = rest.trim_start();
    }
    if let Some(after_prefix) = s.strip_prefix("Exception in thread \"") {
        if let Some(end_quote) = after_prefix.find("\" ") {
            s = after_prefix[end_quote + 2..].trim_start();
            had_wrapper = true;
        }
    }
    if let Some(rest) = s.strip_prefix("Suppressed: ") {
        s = rest.trim_start();
        had_wrapper = true;
    }
    (s, had_wrapper)
}

fn is_valid_jvm_exception_ident(tok: &str, strict_suffix: bool) -> bool {
    if tok.is_empty()
        || tok.starts_with("http")
        || tok.starts_with('/')
        || tok.contains('/')
        || tok.starts_with('.')
        || tok.ends_with('.')
    {
        return false;
    }
    let valid_chars = tok
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$'));
    if !valid_chars {
        return false;
    }
    let last_seg = tok.rsplit('.').next().unwrap_or(tok);
    let starts_upper = last_seg
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase());
    if !starts_upper {
        return false;
    }
    let has_exc_suffix = [
        "Exception",
        "Error",
        "Throwable",
        "Failure",
        "Fault",
        "Timeout",
    ]
    .iter()
    .any(|suf| last_seg.ends_with(suf));

    if strict_suffix {
        has_exc_suffix
    } else {
        has_exc_suffix || (tok.contains('.') && last_seg.len() >= 3)
    }
}

fn parse_jvm_exception_header(s: &str, strict_suffix: bool) -> Option<(String, String)> {
    if s.is_empty() || s.starts_with("at ") {
        return None;
    }
    let (cls_raw, msg_raw) = match s.split_once(':') {
        Some((c, m)) => (c.trim(), m.trim()),
        None => (s.trim(), ""),
    };
    if !is_valid_jvm_exception_ident(cls_raw, strict_suffix) {
        return None;
    }
    // Filter out plain log prefixes like `INFO:` or `ERROR:`
    if cls_raw.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
        return None;
    }
    Some((cls_raw.to_string(), msg_raw.to_string()))
}

fn parse_python_exception_header(s: &str) -> Option<(String, String)> {
    if s.is_empty() {
        return None;
    }
    let (cls_raw, msg_raw) = match s.split_once(':') {
        Some((c, m)) => (c.trim(), m.trim()),
        None => (s.trim(), ""),
    };
    if cls_raw.is_empty()
        || cls_raw.contains(' ')
        || cls_raw.starts_with("http")
        || cls_raw.contains('/')
    {
        return None;
    }
    let valid_chars = cls_raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'));
    if !valid_chars {
        return None;
    }
    let last = cls_raw.rsplit('.').next().unwrap_or(cls_raw);
    let is_exc = [
        "Error",
        "Exception",
        "Warning",
        "Failure",
        "Exit",
        "Interrupt",
        "Timeout",
    ]
    .iter()
    .any(|suf| last.ends_with(suf));
    if is_exc {
        Some((cls_raw.to_string(), msg_raw.to_string()))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// FaultSpecV1, WireFrame, recommended flags & FlakeAxis synthesis
// ---------------------------------------------------------------------------

struct FaultSynthesis {
    fault_spec: Option<FaultSpecV1>,
    wire_frames: Vec<WireFrame>,
    recommended_flags: Vec<String>,
    inferred_axis: Option<FlakeAxis>,
    rpc_status: Option<String>,
    rpc_method: Option<String>,
}

fn synthesize_fault_and_axis(
    full_text: &str,
    lines: &[String],
    exception_class: &str,
    message: &str,
    python_hash_seed: Option<u32>,
    worker_prefix_tests: &[String],
) -> FaultSynthesis {
    let lower = full_text.to_ascii_lowercase();
    let exc_lower = exception_class.to_ascii_lowercase();

    let (authority, url_path) = extract_best_authority_and_path(lines);
    let grpc_method = extract_best_grpc_method(lines);
    let grpc_status = extract_best_grpc_status(lines);

    // 1. BindException / Address already in use / EADDRINUSE
    if exc_lower.contains("bindexception")
        || lower.contains("bindexception")
        || lower.contains("address already in use")
        || lower.contains("eaddrinuse")
        || lower.contains("port already in use")
    {
        return FaultSynthesis {
            fault_spec: None,
            wire_frames: Vec::new(),
            recommended_flags: vec!["--port-isolation".to_string()],
            inferred_axis: Some(FlakeAxis::ExternalIoOrNetworkFault),
            rpc_status: None,
            rpc_method: None,
        };
    }

    // 2. HTTP/2 RST_STREAM / StreamResetException / GOAWAY
    if lower.contains("rst_stream")
        || exc_lower.contains("streamresetexception")
        || lower.contains("streamresetexception")
        || lower.contains("goaway")
        || lower.contains("stream was reset")
    {
        let rule = FaultRule {
            boundary: FaultBoundary::Http,
            authority,
            path_or_method: url_path.clone(),
            nth_call: None,
            seed: None,
            action: FaultAction::StreamReset,
        };
        let inline = rule.to_inline_string();
        let spec = FaultSpecV1 {
            schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
            description: Some("Synthesized HTTP/2 stream reset fault from imported failure".to_string()),
            rules: vec![rule],
        };
        let payload = format!("HTTP/2 RST_STREAM\n{exception_class}: {message}").into_bytes();
        let wire_frame = WireFrame {
            conn_id: 1,
            protocol: WireProtocol::Http,
            direction: WireDirection::Inbound,
            seq: 1,
            payload_bytes: payload,
        };
        return FaultSynthesis {
            fault_spec: Some(spec),
            wire_frames: vec![wire_frame],
            recommended_flags: vec!["--fault-spec".to_string(), inline],
            inferred_axis: Some(FlakeAxis::ExternalIoOrNetworkFault),
            rpc_status: Some("RST_STREAM".to_string()),
            rpc_method: url_path,
        };
    }

    // 3. gRPC StatusRuntimeException / StatusException / _InactiveRpcError
    let is_grpc = exc_lower.contains("statusruntimeexception")
        || exc_lower.contains("statusexception")
        || exc_lower.contains("inactiverpcerror")
        || lower.contains("io.grpc.statusruntimeexception")
        || (grpc_status.is_some() && (lower.contains("grpc") || grpc_method.is_some()));

    if is_grpc {
        let status = grpc_status.unwrap_or_else(|| "UNAVAILABLE".to_string());
        let action = if status == "DEADLINE_EXCEEDED" {
            FaultAction::DelayMs {
                delay_ms: DEFAULT_TIMEOUT_DELAY_MS,
            }
        } else {
            FaultAction::StatusCode {
                code: status.clone(),
            }
        };
        let rule = FaultRule {
            boundary: FaultBoundary::Grpc,
            authority,
            path_or_method: grpc_method.clone(),
            nth_call: None,
            seed: None,
            action,
        };
        let inline = rule.to_inline_string();
        let spec = FaultSpecV1 {
            schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
            description: Some(format!(
                "Synthesized gRPC {status} fault from imported failure"
            )),
            rules: vec![rule],
        };
        let method_disp = grpc_method.as_deref().unwrap_or("");
        let payload = format!("grpc-status: {status}\ngrpc-method: {method_disp}").into_bytes();
        let wire_frame = WireFrame {
            conn_id: 1,
            protocol: WireProtocol::Grpc,
            direction: WireDirection::Inbound,
            seq: 1,
            payload_bytes: payload,
        };
        return FaultSynthesis {
            fault_spec: Some(spec),
            wire_frames: vec![wire_frame],
            recommended_flags: vec!["--fault-spec".to_string(), inline],
            inferred_axis: Some(FlakeAxis::ExternalIoOrNetworkFault),
            rpc_status: Some(status),
            rpc_method: grpc_method,
        };
    }

    // 4. TimeoutException / SocketTimeoutException / asyncio.TimeoutError / ReadTimeout
    if exc_lower.contains("timeout")
        || lower.contains("timeoutexception")
        || lower.contains("sockettimeoutexception")
        || lower.contains("asyncio.timeouterror")
        || lower.contains("readtimeout")
        || lower.contains("timed out")
    {
        let rule = FaultRule {
            boundary: FaultBoundary::Socket,
            authority,
            path_or_method: url_path,
            nth_call: None,
            seed: None,
            action: FaultAction::DelayMs {
                delay_ms: DEFAULT_TIMEOUT_DELAY_MS,
            },
        };
        let inline = rule.to_inline_string();
        let spec = FaultSpecV1 {
            schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
            description: Some("Synthesized socket delay fault from imported timeout failure".to_string()),
            rules: vec![rule],
        };
        return FaultSynthesis {
            fault_spec: Some(spec),
            wire_frames: Vec::new(),
            recommended_flags: vec![
                "--queue-delay".to_string(),
                "500".to_string(),
                "--clock-epoch".to_string(),
                "midnight".to_string(),
                "--fault-spec".to_string(),
                inline,
            ],
            inferred_axis: Some(FlakeAxis::TimeOrDeadlineMargin),
            rpc_status: None,
            rpc_method: None,
        };
    }

    // 5. ConcurrentModificationException / Deadlock / Race
    if exc_lower.contains("concurrentmodificationexception")
        || exc_lower.contains("deadlock")
        || lower.contains("concurrentmodificationexception")
        || lower.contains("deadlock")
        || lower.contains("data race")
        || lower.contains("race condition")
    {
        return FaultSynthesis {
            fault_spec: None,
            wire_frames: Vec::new(),
            recommended_flags: vec![
                "--strategy".to_string(),
                "pct".to_string(),
                "--detect-races".to_string(),
            ],
            inferred_axis: Some(FlakeAxis::ThreadOrAsyncScheduleRace),
            rpc_status: None,
            rpc_method: None,
        };
    }

    // 6. Test-order pollution / collection hash order / statistical heuristics
    if !worker_prefix_tests.is_empty() {
        return FaultSynthesis {
            fault_spec: None,
            wire_frames: Vec::new(),
            recommended_flags: vec!["--test-order-seed".to_string(), "1".to_string()],
            inferred_axis: Some(FlakeAxis::TestOrderPollution),
            rpc_status: None,
            rpc_method: None,
        };
    }

    if python_hash_seed.is_some() {
        return FaultSynthesis {
            fault_spec: None,
            wire_frames: Vec::new(),
            recommended_flags: vec!["--collection-shuffle".to_string()],
            inferred_axis: Some(FlakeAxis::CollectionHashOrder),
            rpc_status: None,
            rpc_method: None,
        };
    }

    FaultSynthesis {
        fault_spec: None,
        wire_frames: Vec::new(),
        recommended_flags: Vec::new(),
        inferred_axis: None,
        rpc_status: None,
        rpc_method: None,
    }
}

fn trim_trailing_punct(s: &str) -> &str {
    s.trim_end_matches(|c: char| matches!(c, ')' | ']' | '}' | ',' | ';' | '\'' | '"' | '.'))
}

fn extract_best_authority_and_path(lines: &[String]) -> (Option<String>, Option<String>) {
    let mut authority: Option<String> = None;
    let mut path: Option<String> = None;

    for line in lines {
        for scheme in ["https://", "http://"] {
            if let Some(pos) = line.find(scheme) {
                let rest = &line[pos + scheme.len()..];
                let end = rest
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ',')
                    })
                    .unwrap_or(rest.len());
                let body = trim_trailing_punct(&rest[..end]);
                if !body.is_empty() {
                    let (auth, p) = match body.find('/') {
                        Some(slash) => (&body[..slash], Some(&body[slash..])),
                        None => (body, None),
                    };
                    let clean_auth = auth.rsplit_once('@').map_or(auth, |(_, host)| host);
                    if !clean_auth.is_empty() && authority.is_none() {
                        authority = Some(clean_auth.to_string());
                    }
                    if let Some(p_raw) = p {
                        let clean = p_raw.split(['?', '#']).next().unwrap_or("");
                        if !clean.is_empty() && path.is_none() {
                            path = Some(clean.to_string());
                        }
                    }
                }
            }
        }
        if authority.is_none() {
            authority = extract_host_port(line);
        }
        if authority.is_some() && path.is_some() {
            break;
        }
    }
    (authority, path)
}

fn extract_host_port(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b':' {
            continue;
        }
        let after = &line[idx + 1..];
        let port_len = after.bytes().take_while(|c| c.is_ascii_digit()).count();
        if port_len == 0 {
            continue;
        }
        let port_str = &after[..port_len];
        if !matches!(port_str.parse::<u16>(), Ok(p) if p >= 1) {
            continue;
        }
        if let Some(next_ch) = after[port_len..].chars().next() {
            if next_ch.is_ascii_alphanumeric() || next_ch == ':' {
                continue;
            }
        }
        let before = &line[..idx];
        let start = before
            .rfind(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'))
            })
            .map(|i| i + 1)
            .unwrap_or(0);
        let host = &before[start..];
        if is_host_candidate(host) {
            return Some(format!("{host}:{port_str}"));
        }
    }
    None
}

fn is_host_candidate(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if host.starts_with('[') && host.ends_with(']') {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.parse::<u8>().is_ok()) {
        return true;
    }
    if parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    {
        if let Some(tld) = parts.last() {
            let lower = tld.to_ascii_lowercase();
            return !SOURCE_FILE_EXTENSIONS.contains(&lower.as_str());
        }
    }
    false
}

fn is_grpc_ident(s: &str, allow_dots: bool) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || (allow_dots && c == '.'))
}

fn extract_best_grpc_method(lines: &[String]) -> Option<String> {
    for line in lines {
        for raw_tok in line.split_whitespace() {
            let tok = trim_trailing_punct(raw_tok)
                .trim_start_matches(|c: char| matches!(c, '(' | '[' | '{' | '\'' | '"'));
            if tok.starts_with("http://") || tok.starts_with("https://") {
                continue;
            }
            let body = tok.strip_prefix('/').unwrap_or(tok);
            if let Some((svc, method)) = body.split_once('/') {
                if svc.contains('.')
                    && is_grpc_ident(svc, true)
                    && is_grpc_ident(method, false)
                {
                    return Some(format!("/{svc}/{method}"));
                }
            }
        }
    }
    None
}

fn extract_best_grpc_status(lines: &[String]) -> Option<String> {
    const GRPC_CODES: &[&str] = &[
        "DEADLINE_EXCEEDED",
        "UNAVAILABLE",
        "RESOURCE_EXHAUSTED",
        "INTERNAL",
        "ABORTED",
        "CANCELLED",
        "UNKNOWN",
        "INVALID_ARGUMENT",
        "NOT_FOUND",
        "ALREADY_EXISTS",
        "PERMISSION_DENIED",
        "FAILED_PRECONDITION",
        "OUT_OF_RANGE",
        "UNIMPLEMENTED",
        "DATA_LOSS",
        "UNAUTHENTICATED",
    ];

    for line in lines {
        let lower = line.to_ascii_lowercase();
        let has_marker = lower.contains("statusruntimeexception")
            || lower.contains("statusexception")
            || lower.contains("inactiverpcerror")
            || lower.contains("status.code.")
            || lower.contains("status$code.")
            || lower.contains("grpc");
        if !has_marker {
            continue;
        }
        for code in GRPC_CODES {
            if contains_ascii_word(line, code) {
                return Some((*code).to_string());
            }
        }
    }
    None
}

fn contains_ascii_word(haystack: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(word) {
        let pos = from + rel;
        let left_ok = pos == 0
            || !haystack[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = pos + word.len();
        let right_ok = after == haystack.len()
            || !haystack[after..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if left_ok && right_ok {
            return true;
        }
        from = pos + word.len();
    }
    false
}

// ---------------------------------------------------------------------------
// Zero-dependency JUnit XML parser
// ---------------------------------------------------------------------------

struct ParsedTestSuite {
    sys_props: BTreeMap<String, String>,
    testcases: Vec<ParsedTestCase>,
}

struct ParsedTestCase {
    classname: String,
    name: String,
    skipped: bool,
    failure: Option<ParsedTestFailure>,
}

struct ParsedTestFailure {
    exc_type: Option<String>,
    message: Option<String>,
    body: Option<String>,
}

fn unescape_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded: Option<char> = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_xml_text_with_cdata(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(start) = rest.find("<![CDATA[") {
            out.push_str(&unescape_xml_entities(&rest[..start]));
            let after_open = &rest[start + 9..];
            if let Some(end) = after_open.find("]]>") {
                out.push_str(&after_open[..end]);
                rest = &after_open[end + 3..];
            } else {
                out.push_str(after_open);
                break;
            }
        } else {
            out.push_str(&unescape_xml_entities(rest));
            break;
        }
    }
    out
}

fn parse_xml_attributes(attr_str: &str) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    let bytes = attr_str.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &attr_str[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let quote = bytes[i];
        if quote == b'"' || quote == b'\'' {
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != quote {
                i += 1;
            }
            let val_raw = &attr_str[val_start..i];
            if i < len {
                i += 1;
            }
            attrs.insert(name.to_string(), unescape_xml_entities(val_raw));
        } else {
            let val_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val_raw = &attr_str[val_start..i];
            attrs.insert(name.to_string(), unescape_xml_entities(val_raw));
        }
    }

    attrs
}

/// Find the end `>` of an XML tag starting at `<` (respecting quoted attribute values).
fn find_tag_close(s: &str, start_lt: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start_lt + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Find the closing tag `</tag>` outside `<![CDATA[...]]>` and comments `<!--...-->`.
fn find_closing_tag(s: &str, from: usize, tag_name: &str) -> Option<(usize, usize)> {
    let close_needle = format!("</{tag_name}>");
    let mut idx = from;
    while idx < s.len() {
        let Some(rel) = s[idx..].find('<') else {
            return None;
        };
        let lt = idx + rel;
        if s[lt..].starts_with("<![CDATA[") {
            if let Some(cd_end) = s[lt + 9..].find("]]>") {
                idx = lt + 9 + cd_end + 3;
                continue;
            }
            return None;
        }
        if s[lt..].starts_with("<!--") {
            if let Some(cm_end) = s[lt + 4..].find("-->") {
                idx = lt + 4 + cm_end + 3;
                continue;
            }
            return None;
        }
        if s[lt..].starts_with(&close_needle) {
            return Some((lt, lt + close_needle.len()));
        }
        // Check whitespace before '>' in closing tag like `</failure >`
        if let Some(after_slash) = s[lt..].strip_prefix("</") {
            if let Some(gt_rel) = after_slash.find('>') {
                let inner = after_slash[..gt_rel].trim();
                if inner == tag_name {
                    return Some((lt, lt + 2 + gt_rel + 1));
                }
            }
        }
        idx = lt + 1;
    }
    None
}

fn parse_junit_xml_suites(xml: &str) -> Result<Vec<ParsedTestSuite>> {
    let mut suites: Vec<ParsedTestSuite> = Vec::new();
    let mut current_suite: Option<ParsedTestSuite> = None;
    let mut current_tc: Option<ParsedTestCase> = None;
    let mut seen_any_suite_or_case = false;
    let mut in_testsuites_wrapper = false;

    let mut pos = 0;
    while pos < xml.len() {
        let Some(rel_lt) = xml[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;

        if xml[lt..].starts_with("<![CDATA[") {
            if let Some(end) = xml[lt + 9..].find("]]>") {
                pos = lt + 9 + end + 3;
                continue;
            }
            break;
        }
        if xml[lt..].starts_with("<!--") {
            if let Some(end) = xml[lt + 4..].find("-->") {
                pos = lt + 4 + end + 3;
                continue;
            }
            break;
        }
        if xml[lt..].starts_with("<?") {
            if let Some(end) = xml[lt + 2..].find("?>") {
                pos = lt + 2 + end + 2;
                continue;
            }
            break;
        }
        if xml[lt..].starts_with("<!") {
            if let Some(gt) = find_tag_close(xml, lt) {
                pos = gt + 1;
                continue;
            }
            break;
        }

        let Some(gt) = find_tag_close(xml, lt) else {
            break;
        };
        let tag_inner = xml[lt + 1..gt].trim();
        pos = gt + 1;

        if tag_inner.is_empty() {
            continue;
        }

        if let Some(closing_name) = tag_inner.strip_prefix('/') {
            let cname = closing_name.trim();
            match cname {
                "testcase" => {
                    if let Some(tc) = current_tc.take() {
                        current_suite
                            .get_or_insert_with(|| ParsedTestSuite {
                                sys_props: BTreeMap::new(),
                                testcases: Vec::new(),
                            })
                            .testcases
                            .push(tc);
                    }
                }
                "testsuite" => {
                    if let Some(tc) = current_tc.take() {
                        current_suite
                            .get_or_insert_with(|| ParsedTestSuite {
                                sys_props: BTreeMap::new(),
                                testcases: Vec::new(),
                            })
                            .testcases
                            .push(tc);
                    }
                    if let Some(suite) = current_suite.take() {
                        suites.push(suite);
                    }
                }
                _ => {}
            }
            continue;
        }

        let self_closing = tag_inner.ends_with('/');
        let clean_inner = tag_inner.strip_suffix('/').unwrap_or(tag_inner).trim();
        let (tag_name, attr_part) = match clean_inner.find(|c: char| c.is_ascii_whitespace()) {
            Some(ws) => (&clean_inner[..ws], &clean_inner[ws..]),
            None => (clean_inner, ""),
        };

        match tag_name {
            "testsuites" => {
                in_testsuites_wrapper = true;
                seen_any_suite_or_case = true;
            }
            "testsuite" => {
                seen_any_suite_or_case = true;
                if let Some(prev) = current_suite.take() {
                    if !prev.testcases.is_empty() || !in_testsuites_wrapper {
                        suites.push(prev);
                    }
                }
                if !self_closing {
                    current_suite = Some(ParsedTestSuite {
                        sys_props: BTreeMap::new(),
                        testcases: Vec::new(),
                    });
                }
            }
            "property" => {
                let attrs = parse_xml_attributes(attr_part);
                if let (Some(k), Some(v)) = (attrs.get("name"), attrs.get("value")) {
                    if let Some(ref mut suite) = current_suite {
                        suite.sys_props.insert(k.clone(), v.clone());
                    }
                }
            }
            "testcase" => {
                seen_any_suite_or_case = true;
                let attrs = parse_xml_attributes(attr_part);
                let tc = ParsedTestCase {
                    classname: attrs.get("classname").cloned().unwrap_or_default(),
                    name: attrs.get("name").cloned().unwrap_or_default(),
                    skipped: false,
                    failure: None,
                };
                if self_closing {
                    current_suite
                        .get_or_insert_with(|| ParsedTestSuite {
                            sys_props: BTreeMap::new(),
                            testcases: Vec::new(),
                        })
                        .testcases
                        .push(tc);
                } else {
                    current_tc = Some(tc);
                }
            }
            "skipped" => {
                if let Some(ref mut tc) = current_tc {
                    tc.skipped = true;
                }
                if !self_closing {
                    if let Some((_, end_close)) = find_closing_tag(xml, pos, "skipped") {
                        pos = end_close;
                    }
                }
            }
            "failure" | "error" => {
                let attrs = parse_xml_attributes(attr_part);
                let exc_type = attrs.get("type").cloned();
                let message = attrs.get("message").cloned();
                let body = if self_closing {
                    None
                } else if let Some((close_start, close_end)) =
                    find_closing_tag(xml, pos, tag_name)
                {
                    let raw_body = &xml[pos..close_start];
                    pos = close_end;
                    let decoded = decode_xml_text_with_cdata(raw_body);
                    if decoded.trim().is_empty() {
                        None
                    } else {
                        Some(decoded)
                    }
                } else {
                    None
                };

                if let Some(ref mut tc) = current_tc {
                    if tc.failure.is_none() {
                        tc.failure = Some(ParsedTestFailure {
                            exc_type,
                            message,
                            body,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(tc) = current_tc.take() {
        current_suite
            .get_or_insert_with(|| ParsedTestSuite {
                sys_props: BTreeMap::new(),
                testcases: Vec::new(),
            })
            .testcases
            .push(tc);
    }
    if let Some(suite) = current_suite.take() {
        suites.push(suite);
    }

    if !seen_any_suite_or_case {
        bail!("no <testsuite> or <testcase> elements found in JUnit XML");
    }

    Ok(suites)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_github_actions_grpc_failure_and_roundtrips_capsule() {
        let log = "\
2026-12-13T04:51:11.1234567Z ##[group]Run ./gradlew test
2026-12-13T04:51:12.0000000Z com.acme.OrderClientTest > testCreateOrder() FAILED
2026-12-13T04:51:12.0001000Z     io.grpc.StatusRuntimeException: UNAVAILABLE: io exception on /orders.OrderService/CreateOrder at orders.internal:9090
2026-12-13T04:51:12.0002000Z         at io.grpc.stub.ClientCalls.toStatusRuntimeException(ClientCalls.java:271)
2026-12-13T04:51:12.0003000Z         at com.acme.OrderClient.createOrder(OrderClient.java:84)
2026-12-13T04:51:12.0004000Z         at com.acme.OrderClientTest.testCreateOrder(OrderClientTest.java:42)
2026-12-13T04:51:12.0005000Z ##[error]Process completed with exit code 1.";

        let imported = import_from_log(log).expect("import GHA gRPC log");
        assert_eq!(imported.detected_format, CiLogFormat::GithubActions);
        assert_eq!(
            imported.capsule.failure_anchor.target_id,
            "com.acme.OrderClientTest#testCreateOrder"
        );
        assert_eq!(
            imported.capsule.failure_anchor.exception_class,
            "io.grpc.StatusRuntimeException"
        );
        assert!(!imported.capsule.failure_anchor.frozen_before_teardown);
        assert_eq!(
            imported.expected_signature.rpc_status.as_deref(),
            Some("UNAVAILABLE")
        );
        assert_eq!(
            imported.expected_signature.rpc_method.as_deref(),
            Some("/orders.OrderService/CreateOrder")
        );
        assert_eq!(
            imported.expected_signature.exception_type.as_deref(),
            Some("io.grpc.StatusRuntimeException")
        );
        assert_eq!(
            imported.inferred_axis,
            Some(FlakeAxis::ExternalIoOrNetworkFault)
        );

        let spec = imported.fault_spec.as_ref().expect("gRPC fault spec");
        assert_eq!(spec.schema_version, FAULT_SPEC_SCHEMA_VERSION);
        assert_eq!(spec.rules.len(), 1);
        assert_eq!(spec.rules[0].boundary, FaultBoundary::Grpc);
        assert_eq!(
            spec.rules[0].authority.as_deref(),
            Some("orders.internal:9090")
        );
        assert_eq!(
            spec.rules[0].path_or_method.as_deref(),
            Some("/orders.OrderService/CreateOrder")
        );
        assert_eq!(
            spec.rules[0].action,
            FaultAction::StatusCode {
                code: "UNAVAILABLE".to_string()
            }
        );

        assert_eq!(imported.capsule.wire_frames.len(), 1);
        assert_eq!(imported.capsule.wire_frames[0].protocol, WireProtocol::Grpc);

        // CapsuleV2 binary roundtrip
        let encoded = imported.capsule.encode_binary();
        let decoded = CapsuleV2::decode_binary(&encoded).expect("decode CapsuleV2");
        assert_eq!(decoded, imported.capsule);
    }

    #[test]
    fn imports_grpc_deadline_exceeded_as_delay_fault() {
        let log = "\
io.grpc.StatusRuntimeException: DEADLINE_EXCEEDED: deadline exceeded after 4999ms on /billing.Ledger/Commit
\tat com.acme.LedgerClient.commit(LedgerClient.java:51)";

        let imported = import_from_log(log).expect("import gRPC deadline exceeded");
        assert_eq!(imported.detected_format, CiLogFormat::JavaStackTrace);
        assert_eq!(
            imported.expected_signature.rpc_status.as_deref(),
            Some("DEADLINE_EXCEEDED")
        );
        let spec = imported.fault_spec.as_ref().expect("gRPC delay fault spec");
        assert_eq!(spec.rules[0].boundary, FaultBoundary::Grpc);
        assert_eq!(
            spec.rules[0].action,
            FaultAction::DelayMs { delay_ms: 5_000 }
        );
    }

    #[test]
    fn imports_gradle_enterprise_http2_stream_reset() {
        let log = "\
> Task :payments:test FAILED
com.acme.PaymentGatewayTest > testChargeRetry() FAILED
    okhttp3.internal.http2.StreamResetException: stream was reset: RST_STREAM
        at okhttp3.internal.http2.Http2Stream.takeHeaders(Http2Stream.kt:148)
        at com.acme.PaymentGateway.charge(PaymentGateway.kt:63)
        at com.acme.PaymentGatewayTest.testChargeRetry(PaymentGatewayTest.kt:29)

Publishing build scan...
https://gradle.com/s/abcdef123456";

        let imported = import_from_log(log).expect("import Gradle Enterprise log");
        assert_eq!(imported.detected_format, CiLogFormat::GradleEnterprise);
        assert_eq!(
            imported.capsule.failure_anchor.target_id,
            "com.acme.PaymentGatewayTest#testChargeRetry"
        );
        assert_eq!(
            imported.inferred_axis,
            Some(FlakeAxis::ExternalIoOrNetworkFault)
        );
        assert_eq!(imported.capsule.wire_frames.len(), 1);
        assert_eq!(imported.capsule.wire_frames[0].protocol, WireProtocol::Http);
        let spec = imported.fault_spec.as_ref().expect("HTTP fault spec");
        assert_eq!(spec.rules[0].boundary, FaultBoundary::Http);
        assert_eq!(spec.rules[0].action, FaultAction::StreamReset);
        assert!(imported
            .recommended_flags
            .iter()
            .any(|f| f == "--fault-spec"));
    }

    #[test]
    fn imports_jenkins_bind_exception_with_port_isolation_recommendation() {
        let log = "\
Started by user ci-bot
[Pipeline] sh
[2026-12-13T04:51:11.000Z] com.acme.ServerBootTest > testStart() FAILED
[2026-12-13T04:51:11.001Z]     java.net.BindException: Address already in use
[2026-12-13T04:51:11.002Z]         at java.base/sun.nio.ch.Net.bind0(Native Method)
[2026-12-13T04:51:11.003Z]         at com.acme.ServerBootTest.testStart(ServerBootTest.java:18)
Build step 'Execute shell' marked build as failure";

        let imported = import_from_log(log).expect("import Jenkins BindException log");
        assert_eq!(imported.detected_format, CiLogFormat::Jenkins);
        assert_eq!(
            imported.capsule.failure_anchor.target_id,
            "com.acme.ServerBootTest#testStart"
        );
        assert_eq!(
            imported.capsule.failure_anchor.exception_class,
            "java.net.BindException"
        );
        assert_eq!(
            imported.inferred_axis,
            Some(FlakeAxis::ExternalIoOrNetworkFault)
        );
        assert!(imported
            .recommended_flags
            .iter()
            .any(|f| f == "--port-isolation"));
    }

    #[test]
    fn imports_pytest_asyncio_timeout_and_python_hash_seed() {
        let log = "\
PYTHONHASHSEED=12345
============================= test session starts ==============================
=================================== FAILURES ===================================
_____________________________ test_async_fetch _________________________________

    async def test_async_fetch():
>       await asyncio.wait_for(fetch_data(), timeout=0.1)

tests/test_client.py:42:
_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _
/usr/lib/python3.11/asyncio/tasks.py:489: in wait_for
    raise exceptions.TimeoutError()
E   asyncio.TimeoutError: timed out waiting for https://api.example.com/v1/items
=========================== short test summary info ============================
FAILED tests/test_client.py::test_async_fetch - asyncio.TimeoutError: timed out";

        let imported = import_from_log(log).expect("import pytest traceback");
        assert_eq!(imported.detected_format, CiLogFormat::PytestTraceback);
        assert_eq!(
            imported.capsule.entropy_header.python_hash_seed,
            Some(12345)
        );
        assert_eq!(
            imported
                .capsule
                .env_file_table
                .env_vars
                .get("PYTHONHASHSEED")
                .map(String::as_str),
            Some("12345")
        );
        assert_eq!(
            imported.capsule.failure_anchor.target_id,
            "tests/test_client.py::test_async_fetch"
        );
        assert_eq!(
            imported.capsule.failure_anchor.exception_class,
            "asyncio.TimeoutError"
        );
        assert_eq!(
            imported.inferred_axis,
            Some(FlakeAxis::TimeOrDeadlineMargin)
        );

        let spec = imported.fault_spec.as_ref().expect("timeout fault spec");
        assert_eq!(spec.rules[0].boundary, FaultBoundary::Socket);
        assert_eq!(
            spec.rules[0].action,
            FaultAction::DelayMs { delay_ms: 5_000 }
        );
        assert_eq!(
            spec.rules[0].authority.as_deref(),
            Some("api.example.com")
        );
        assert_eq!(spec.rules[0].path_or_method.as_deref(), Some("/v1/items"));
        assert!(imported
            .recommended_flags
            .iter()
            .any(|f| f == "--queue-delay"));
        assert!(imported
            .recommended_flags
            .iter()
            .any(|f| f == "--clock-epoch"));
    }

    #[test]
    fn imports_junit_xml_with_prefix_tests_caused_by_entities_and_cdata() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.OrderSuite" tests="3" failures="1" errors="0">
  <properties>
    <property name="user.timezone" value="America/New_York"/>
  </properties>
  <testcase classname="com.example.OrderSuite" name="testWarmupOne" time="0.01"/>
  <testcase classname="com.example.OrderSuite" name="testWarmupTwo" time="0.02"/>
  <testcase classname="com.example.OrderSuite" name="testOrderTotal" time="0.05">
    <failure message="expected &lt;42&gt; but was &lt;0&gt;" type="org.opentest4j.AssertionFailedError"><![CDATA[org.opentest4j.AssertionFailedError: expected <42> but was <0>
	at com.example.OrderSuite.testOrderTotal(OrderSuite.java:44)
Caused by: java.lang.IllegalStateException: cache stale for key <42>
	at com.example.OrderCache.get(OrderCache.java:19)]]></failure>
  </testcase>
</testsuite>"#;

        let failures = import_from_junit_xml(xml).expect("import JUnit XML");
        assert_eq!(failures.len(), 1);
        let f = &failures[0];
        assert_eq!(f.detected_format, CiLogFormat::JunitXml);
        assert_eq!(
            f.capsule.failure_anchor.target_id,
            "com.example.OrderSuite#testOrderTotal"
        );
        assert_eq!(
            f.capsule.env_file_table.worker_prefix_tests,
            vec![
                "com.example.OrderSuite#testWarmupOne".to_string(),
                "com.example.OrderSuite#testWarmupTwo".to_string(),
            ]
        );
        assert_eq!(
            f.capsule.failure_anchor.exception_class,
            "java.lang.IllegalStateException"
        );
        assert!(f.capsule.failure_anchor.message.contains("<42>"));
        assert!(f
            .expected_signature
            .assertion_contains
            .iter()
            .any(|a| a.contains("<42>")));
        assert_eq!(
            f.capsule.entropy_header.timezone,
            "America/New_York"
        );
        assert_eq!(f.inferred_axis, Some(FlakeAxis::TestOrderPollution));
    }

    #[test]
    fn imports_from_file_for_both_xml_and_log() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let xml_path = dir.path().join("TEST-suite.xml");
        fs::write(
            &xml_path,
            r#"<testsuite name="S"><testcase classname="pkg.T" name="ok"/><testcase classname="pkg.T" name="bad"><error type="java.lang.RuntimeException" message="boom"/></testcase></testsuite>"#,
        )
        .expect("write xml");

        let xml_res = import_from_file(&xml_path).expect("import xml file");
        assert_eq!(xml_res.len(), 1);
        assert_eq!(xml_res[0].detected_format, CiLogFormat::JunitXml);
        assert_eq!(
            xml_res[0].capsule.env_file_table.worker_prefix_tests,
            vec!["pkg.T#ok".to_string()]
        );

        let log_path = dir.path().join("ci.log");
        fs::write(
            &log_path,
            "java.util.ConcurrentModificationException: map mutated during iteration\n\tat pkg.Cache.scan(Cache.scala:27)",
        )
        .expect("write log");

        let log_res = import_from_file(&log_path).expect("import log file");
        assert_eq!(log_res.len(), 1);
        assert_eq!(log_res[0].detected_format, CiLogFormat::JavaStackTrace);
        assert_eq!(
            log_res[0].inferred_axis,
            Some(FlakeAxis::ThreadOrAsyncScheduleRace)
        );

        let missing = dir.path().join("does-not-exist.log");
        assert!(import_from_file(&missing).is_err());
    }

    #[test]
    fn deterministic_master_seed_and_error_paths() {
        assert!(import_from_log("   \n\t  ").is_err());
        assert!(import_from_junit_xml("<notjunit/>").is_err());

        let passing_xml = r#"<testsuite><testcase classname="A" name="b"/></testsuite>"#;
        assert!(import_from_junit_xml(passing_xml)
            .expect("passing junit xml")
            .is_empty());

        let log = "java.lang.AssertionError: boom\n\tat pkg.FooTest.bar(FooTest.java:10)";
        let first = import_from_log(log).expect("first import");
        let second = import_from_log(log).expect("second import");
        assert_eq!(
            first.capsule.entropy_header.master_entropy_seed,
            second.capsule.entropy_header.master_entropy_seed
        );
        assert_ne!(first.capsule.entropy_header.master_entropy_seed, 0);

        let json = serde_json::to_string(&first).expect("serialize ImportedFailure");
        let roundtrip: ImportedFailure =
            serde_json::from_str(&json).expect("deserialize ImportedFailure");
        assert_eq!(roundtrip, first);
    }

    #[test]
    fn scrubs_sensitive_sys_props_env_vars_and_urls_while_preserving_normal_props() {
        struct EnvGuard(&'static str);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        const ENV_KEY: &str = "REWIND_IMPORT_TEST_SECRET";
        const AMBIENT_SECRET: &str = "ambient_ci_secret_value_42";
        std::env::set_var(ENV_KEY, AMBIENT_SECRET);
        let _guard = EnvGuard(ENV_KEY);

        let log = format!(
            "Command: java -Ddb.password=mysecret123 -Durl=https://user:pass123456@example.com/api \
             -Dtoken=ghp_abcdefghijklmnopqrstuvwxyz0123456789 \
             -Daws.id=AKIAIOSFODNN7EXAMPLE -Dambient.copy={AMBIENT_SECRET} \
             -Duser.timezone=UTC -Dapp.mode=test\n\
             TZ=UTC LANG=en_US.UTF-8\n\
             com.acme.ClientTest > testApi() FAILED\n\
             java.lang.RuntimeException: failed calling https://user:pass123456@example.com/api\n\
             \tat com.acme.ClientTest.testApi(ClientTest.java:14)"
        );

        let imported = import_from_log(&log).expect("import log with secrets");
        let props = &imported.capsule.env_file_table.sys_props;
        assert_eq!(props.get("db.password").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(
            props.get("url").map(String::as_str),
            Some("https://user:[REDACTED]@example.com/api")
        );
        assert_eq!(props.get("token").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(props.get("aws.id").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(
            props.get("ambient.copy").map(String::as_str),
            Some("[REDACTED:REWIND_IMPORT_TEST_SECRET]")
        );
        assert_eq!(props.get("user.timezone").map(String::as_str), Some("UTC"));
        assert_eq!(props.get("app.mode").map(String::as_str), Some("test"));

        let env = &imported.capsule.env_file_table.env_vars;
        assert_eq!(env.get("TZ").map(String::as_str), Some("UTC"));
        assert_eq!(env.get("LANG").map(String::as_str), Some("en_US.UTF-8"));

        assert!(!imported.capsule.failure_anchor.message.contains("pass123456"));
        assert!(imported
            .capsule
            .failure_anchor
            .message
            .contains("https://user:[REDACTED]@example.com/api"));
        assert!(!imported.summary.contains("pass123456"));
    }
}
