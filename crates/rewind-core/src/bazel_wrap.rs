//! Bazel `--run_under` wrapper (`rewind bazel-wrap`).
//!
//! Detects whether a Bazel test binary is a JVM target (`.jar`, `java`, or a
//! `rules_java` / `rules_kotlin` / `rules_scala` wrapper stub) or a Python
//! target (`rules_python` stub, `.py`/`.pyz`, or `python` binary), injects the
//! appropriate Rewind instrumentation flags and environment variables, executes
//! the wrapped test command, and upholds Bazel's zero-pollution guarantee by
//! writing `rewind-bazel-capsule.json` into `TEST_UNDECLARED_OUTPUTS_DIR` only
//! when the run fails (or `always_emit_report` is enabled).
//!
//! # Secrets
//!
//! The executable plan ([`BazelWrappedInvocation`], with real environment values) is
//! private: it is not `Serialize` and is never written anywhere. Everything the wrapper
//! itself writes (the JSON/human report, the capsule, `next` pointers, error messages) is
//! built from a public view ([`BazelPublicInvocation`]) whose strings went through
//! [`SecretScrubber`]. User `--env` values are never written, not even hashed: only their
//! keys, with the value `[REDACTED]`. The child's own pass-through output is not rewritten.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const BAZEL_CAPSULE_SCHEMA_VERSION: &str = "rewind-bazel-capsule/v1";
pub const BAZEL_CAPSULE_FILENAME: &str = "rewind-bazel-capsule.json";
/// Placeholder written instead of a secret (user `--env` values, pattern matches).
pub const REDACTED: &str = "[REDACTED]";

const STUB_SNIFF_BYTES: usize = 8192;
const EXCERPT_MAX_CHARS: usize = 8192;
/// Known values of NON-sensitive names shorter than this are not substituted (they would
/// redact ordinary words such as `true` or `ci` everywhere); such values are still never
/// written by the wrapper itself, only possibly echoed inside child output excerpts.
const KNOWN_SECRET_MIN_LEN: usize = 6;
/// Known values of SENSITIVE names ([`is_sensitive_name`]) are substituted from this length.
/// Shorter ones (1-2 chars) cannot be substituted without destroying the text, so any
/// excerpt containing one is omitted entirely (fail closed).
const SENSITIVE_SECRET_MIN_LEN: usize = 3;
/// Substrings that make a variable / flag / key NAME sensitive. Applied to names only, so
/// broad entries (`pin`, `key`, `session`) over-redact rather than leak.
const SECRET_KEY_PATTERNS: &[&str] = &[
    "password",
    "passwd",
    "pass",
    "pwd",
    "pin",
    "secret",
    "token",
    "key",
    "auth",
    "credential",
    "cookie",
    "session",
    "signature",
    "private",
];
/// Names that match a pattern above but are known not to hold secrets (the shell's working
/// directory and bazel-wrap's own session-report property / environment variable).
const NON_SECRET_NAMES: &[&str] = &[
    "pwd",
    "oldpwd",
    "rewind.sessionreport",
    "rewind_session_report",
];

/// Whether a variable / flag / key name looks like it carries a secret.
pub fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let bare = lower.trim_start_matches('-');
    let bare = bare.strip_prefix('d').filter(|_| lower.starts_with("-d")).unwrap_or(bare);
    if NON_SECRET_NAMES.contains(&bare) {
        return false;
    }
    SECRET_KEY_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Redacts secrets from strings the wrapper writes.
///
/// Two layers, applied in order:
/// 1. **Known-value scrubbing (exact).** Every value passed via `--env` and every value of a
///    variable in the wrapper's own environment whose name looks sensitive
///    ([`is_sensitive_name`]) is replaced wherever it occurs by `[REDACTED:<NAME>]`: from
///    3 characters for sensitive names, from 6 for other `--env` names (so `--env MODE=ci`
///    does not redact every "ci"). The password part of a URL-userinfo value
///    (`scheme://user:pass@host`) is registered as a known value too.
/// 2. **Pattern scrubbing (best-effort).** `--password=…` / `--token …` style flags,
///    `-Dsome.secret.key=…`, `-Psome.secret.key=…`, `key=value` / `"key": "value"` pairs whose key looks
///    sensitive, `Authorization:` headers, `Bearer` tokens and URL userinfo are replaced by
///    `[REDACTED]`. Heuristics can miss secrets in unusual shapes and can over-redact
///    harmless values; only layer 1 is a guarantee.
///
/// **Excerpt omission (fail closed).** A sensitive-named value of 1-2 characters cannot be
/// substituted reliably. If such a value occurs in a stdout/stderr excerpt,
/// [`SecretScrubber::scrub_excerpt`] drops the whole excerpt and writes
/// `[excerpt omitted: value of <NAME> is too short to scrub reliably]`; an argument equal
/// to such a value is written as `[REDACTED:<NAME>]`.
#[derive(Clone, Default)]
pub struct SecretScrubber {
    /// `(value, name)`, longest value first so overlapping secrets are fully replaced.
    known: Vec<(String, String)>,
    /// `(value, name)` of sensitive-named values too short to substitute.
    too_short: Vec<(String, String)>,
}

impl std::fmt::Debug for SecretScrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretScrubber")
            .field("known_values", &self.known.len())
            .finish()
    }
}

impl SecretScrubber {
    /// Build a scrubber from `(name, value)` pairs whose values are known secrets.
    pub fn new<'a, I>(known: I) -> Self
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut too_short: Vec<(String, String)> = Vec::new();
        for (name, value) in known {
            push_known_secret(&mut out, &mut too_short, name, value);
            if let Some(userinfo) = url_userinfo_secret(value) {
                push_known_secret(&mut out, &mut too_short, name, userinfo);
            }
            // A multi-line value (PEM key, kubeconfig) can be cut by the bounded output tail,
            // which drops the first partial line: register each line on its own so the
            // surviving lines are still recognised.
            if value.contains('\n') && !name.is_empty() {
                for line in value.split('\n').map(|l| l.trim_end_matches('\r')) {
                    if line.len() >= KNOWN_SECRET_MIN_LEN {
                        out.push((line.to_string(), name.to_string()));
                    }
                }
            }
        }
        out.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        out.dedup_by(|a, b| a.0 == b.0);
        Self { known: out, too_short }
    }

    /// Scrub a child-output excerpt; omits it entirely when it contains a sensitive value
    /// too short to substitute.
    pub fn scrub_excerpt(&self, text: &str) -> String {
        if let Some((_, name)) = self.too_short.iter().find(|(v, _)| text.contains(v.as_str())) {
            return format!("[excerpt omitted: value of {name} is too short to scrub reliably]");
        }
        self.scrub(text)
    }

    /// Build a scrubber pre-loaded with sensitive values from the current process environment.
    pub fn from_ambient_env() -> Self {
        let env_pairs: Vec<(String, String)> = std::env::vars()
            .filter(|(k, v)| !v.is_empty() && is_sensitive_name(k))
            .collect();
        Self::new(env_pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
    }

    /// Scrubber for one wrapper run: `--env` values plus sensitive ambient variables.
    pub fn for_wrap(cfg: &BazelWrapConfig, bazel_env: &BazelTestEnv) -> Self {
        Self::new(
            cfg.extra_env
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .chain(
                    bazel_env
                        .sensitive_env
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str())),
                ),
        )
    }

    pub fn scrub(&self, input: &str) -> String {
        self.scrub_cow(input).into_owned()
    }

    /// Scrub without allocating when nothing matches.
    pub fn scrub_cow<'s>(&self, input: &'s str) -> Cow<'s, str> {
        let mut text: Cow<'s, str> = Cow::Borrowed(input);
        for (value, name) in &self.known {
            if text.contains(value.as_str()) {
                text = Cow::Owned(text.replace(value.as_str(), &format!("[REDACTED:{name}]")));
            }
        }
        match scrub_secret_patterns(&text) {
            Some(patterned) => Cow::Owned(patterned),
            None => text,
        }
    }

    /// Scrub an argv, additionally redacting the value that follows a sensitive
    /// space-separated flag (`--password VALUE`).
    pub fn scrub_argv(&self, args: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(args.len());
        let mut redact_next = false;
        for arg in args {
            if redact_next && !arg.starts_with('-') {
                out.push(REDACTED.to_string());
                redact_next = false;
                continue;
            }
            redact_next = is_sensitive_bare_flag(arg);
            if let Some((_, name)) = self.too_short.iter().find(|(v, _)| v == arg) {
                out.push(format!("[REDACTED:{name}]"));
                continue;
            }
            out.push(self.scrub(arg));
        }
        out
    }
}

fn push_known_secret(
    out: &mut Vec<(String, String)>,
    too_short: &mut Vec<(String, String)>,
    name: &str,
    value: &str,
) {
    if name.is_empty() || value.is_empty() {
        return;
    }
    let min = if is_sensitive_name(name) {
        SENSITIVE_SECRET_MIN_LEN
    } else {
        KNOWN_SECRET_MIN_LEN
    };
    if value.len() >= min {
        out.push((value.to_string(), name.to_string()));
    } else if is_sensitive_name(name) {
        too_short.push((value.to_string(), name.to_string()));
    }
}

/// `--password` / `-token` without an inline `=value`.
fn is_sensitive_bare_flag(word: &str) -> bool {
    word.starts_with('-') && !word.contains('=') && {
        let name = word.trim_start_matches('-');
        !name.is_empty() && is_sensitive_name(name)
    }
}

/// End of the authority part of a URL starting at `a` (just after `://`).
fn url_authority_end(bytes: &[u8], a: usize) -> usize {
    let mut e = a;
    while e < bytes.len()
        && !matches!(bytes[e], b'/' | b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b'`')
        && !bytes[e].is_ascii_whitespace()
    {
        e += 1;
    }
    e
}

/// The secret part of the first URL userinfo in `value` (password if `user:pass`, else the
/// whole userinfo, which is how bare tokens are passed).
fn url_userinfo_secret(value: &str) -> Option<&str> {
    let a = value.find("://")? + 3;
    let e = url_authority_end(value.as_bytes(), a);
    let at = a + value[a..e].rfind('@')?;
    let userinfo = &value[a..at];
    let secret = userinfo.split_once(':').map_or(userinfo, |(_, p)| p);
    (!secret.is_empty()).then_some(secret)
}

fn push_redaction_span(text: &str, spans: &mut Vec<(usize, usize)>, s: usize, e: usize) {
    if s < e && !text[s..].starts_with("[REDACTED") {
        spans.push((s, e));
    }
}

/// Lower-cased names that, in the free-text `Name: message` form only, label an error or a
/// test status rather than a secret.
fn is_status_word(lower_name: &str) -> bool {
    ["error", "exception", "failure", "warning"]
        .iter()
        .any(|suffix| lower_name.ends_with(suffix))
        || matches!(lower_name, "pass" | "passed" | "passes" | "passing")
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

/// Span of a value starting at `i` (after optional blanks): a quoted string or a bare token.
fn value_span(bytes: &[u8], mut i: usize) -> (usize, usize) {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
        let q = bytes[i];
        let s = i + 1;
        let mut e = s;
        while e < bytes.len() && bytes[e] != q && bytes[e] != b'\n' {
            e += 1;
        }
        return (s, e);
    }
    let mut e = i;
    while e < bytes.len()
        && !bytes[e].is_ascii_whitespace()
        && !matches!(bytes[e], b'&' | b';' | b',' | b'"' | b'\'' | b'<' | b'>' | b')' | b'}')
    {
        e += 1;
    }
    (i, e)
}

/// Best-effort pattern scrubbing; `None` when nothing matched.
fn scrub_secret_patterns(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lb = lower.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();

    // URL userinfo: scheme://user:pass@host -> scheme://user:[REDACTED]@host
    let mut from = 0;
    while let Some(rel) = text[from..].find("://") {
        let a = from + rel + 3;
        let e = url_authority_end(bytes, a);
        if let Some(at) = text[a..e].rfind('@') {
            let at = a + at;
            let s = text[a..at].find(':').map_or(a, |c| a + c + 1);
            push_redaction_span(text, &mut spans, s, at);
        }
        from = a;
    }

    // Authorization headers: redact the whole header value (to end of line / closing quote).
    let mut from = 0;
    while let Some(rel) = lower[from..].find("authorization") {
        let mut j = from + rel + "authorization".len();
        from = j;
        if j < lb.len() && matches!(lb[j], b'"' | b'\'') {
            j += 1;
        }
        while j < lb.len() && matches!(lb[j], b' ' | b'\t') {
            j += 1;
        }
        if j >= lb.len() || lb[j] != b':' {
            continue;
        }
        j += 1;
        while j < lb.len() && matches!(lb[j], b' ' | b'\t') {
            j += 1;
        }
        let quote = (j < lb.len() && matches!(lb[j], b'"' | b'\'')).then(|| lb[j]);
        if quote.is_some() {
            j += 1;
        }
        let mut e = j;
        while e < lb.len()
            && !matches!(lb[e], b'\n' | b'\r')
            && quote.map_or(!matches!(lb[e], b'"' | b'\''), |q| lb[e] != q)
        {
            e += 1;
        }
        push_redaction_span(text, &mut spans, j, e);
    }

    // Bearer tokens anywhere.
    let mut from = 0;
    while let Some(rel) = lower[from..].find("bearer ") {
        let i = from + rel;
        from = i + 7;
        if i > 0 && lb[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let (s, e) = value_span(bytes, i + 7);
        push_redaction_span(text, &mut spans, s, e);
    }

    // key=value, key: value, "key": "value", -Dsome.secret.key=value, -Psome.secret.key=value, --password=value.
    for j in 0..bytes.len() {
        let c = bytes[j];
        if c != b'=' && c != b':' {
            continue;
        }
        let next = bytes.get(j + 1).copied();
        if next == Some(b'=') || (j > 0 && bytes[j - 1] == b'=') {
            continue;
        }
        let quoted_key = j > 0 && matches!(bytes[j - 1], b'"' | b'\'');
        if c == b':' && !(quoted_key || next == Some(b' ')) {
            continue;
        }
        let k = if quoted_key { j - 1 } else { j };
        let mut ks = k;
        while ks > 0 && is_key_byte(bytes[ks - 1]) {
            ks -= 1;
        }
        if ks == k || !is_sensitive_name(&lower[ks..k]) {
            continue;
        }
        // Free-text `Name: message` (unquoted key, colon): exception / status lines such as
        // `KeyError: 'x'`, `InvalidKeyException: ...`, `--- PASS: TestFoo` are failure
        // evidence, not secrets.
        if c == b':' && !quoted_key && is_status_word(&lower[ks..k]) {
            continue;
        }
        let (s, e) = value_span(bytes, j + 1);
        push_redaction_span(text, &mut spans, s, e);
    }

    // Space-separated sensitive flags: `--token VALUE`.
    let mut words = text
        .split_ascii_whitespace()
        .map(|w| (w.as_ptr() as usize - text.as_ptr() as usize, w))
        .peekable();
    while let Some((_, w)) = words.next() {
        if is_sensitive_bare_flag(w.trim_start_matches(['"', '\''])) {
            if let Some(&(pos, nw)) = words.peek() {
                if !nw.starts_with('-') {
                    let (s, e) = value_span(bytes, pos);
                    push_redaction_span(text, &mut spans, s, e.max(s));
                }
            }
        }
    }

    if spans.is_empty() {
        return None;
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (s, e) in spans {
        if s < pos {
            // Overlaps the redaction just emitted: extend it, no second marker.
            pos = pos.max(e);
            continue;
        }
        out.push_str(&text[pos..s]);
        out.push_str(REDACTED);
        pos = e;
    }
    out.push_str(&text[pos..]);
    Some(out)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BazelTargetKind {
    Jvm,
    Python,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelTestEnv {
    pub test_undeclared_outputs_dir: Option<PathBuf>,
    pub test_target: Option<String>,
    pub test_workspace: Option<String>,
    pub test_tmpdir: Option<PathBuf>,
    pub test_srcdir: Option<PathBuf>,
    pub test_shard_index: Option<u32>,
    pub test_total_shards: Option<u32>,
    pub test_bridge_test_only: Option<String>,
    /// `TEST_RUN_NUMBER` (1-based run under `--runs_per_test`), when Bazel exports it.
    #[serde(default)]
    pub test_run_number: Option<u32>,
    pub existing_pythonpath: Option<String>,
    pub existing_java_tool_options: Option<String>,
    pub existing_pythonhashseed: Option<String>,
    /// Ambient variables whose name looks sensitive (value length >= 6): known secrets
    /// for [`SecretScrubber`]. Never serialized.
    #[serde(skip)]
    pub sensitive_env: Vec<(String, String)>,
}

impl BazelTestEnv {
    /// Capture Bazel test environment variables from the current process.
    pub fn from_env() -> Self {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        Self::from_map(&env)
    }

    /// Construct a `BazelTestEnv` from an explicit environment variable map.
    pub fn from_map(env: &BTreeMap<String, String>) -> Self {
        Self {
            test_undeclared_outputs_dir: non_empty_str(env, "TEST_UNDECLARED_OUTPUTS_DIR")
                .map(PathBuf::from),
            test_target: non_empty_str(env, "TEST_TARGET"),
            test_workspace: non_empty_str(env, "TEST_WORKSPACE"),
            test_tmpdir: non_empty_str(env, "TEST_TMPDIR").map(PathBuf::from),
            test_srcdir: non_empty_str(env, "TEST_SRCDIR").map(PathBuf::from),
            test_shard_index: non_empty_str(env, "TEST_SHARD_INDEX")
                .and_then(|s| s.parse::<u32>().ok()),
            test_total_shards: non_empty_str(env, "TEST_TOTAL_SHARDS")
                .and_then(|s| s.parse::<u32>().ok()),
            test_bridge_test_only: non_empty_str(env, "TEST_BRIDGE_TEST_ONLY"),
            test_run_number: non_empty_str(env, "TEST_RUN_NUMBER")
                .and_then(|s| s.parse::<u32>().ok()),
            existing_pythonpath: non_empty_str(env, "PYTHONPATH"),
            existing_java_tool_options: non_empty_str(env, "JAVA_TOOL_OPTIONS"),
            existing_pythonhashseed: non_empty_str(env, "PYTHONHASHSEED"),
            sensitive_env: env
                .iter()
                // Ambient values shorter than 6 are ignored (never substituted, never trigger
                // excerpt omission): login shells carry e.g. XDG_SESSION_ID=3,
                // XDG_SESSION_TYPE=tty. Only explicit --env values get the stricter rules.
                .filter(|(k, v)| v.len() >= KNOWN_SECRET_MIN_LEN && is_sensitive_name(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }
}

/// Wrapper configuration. Holds user secrets (`extra_env`), so it is deliberately not
/// `Serialize`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BazelWrapConfig {
    pub seed: u64,
    pub strategy: String,
    pub agent_jar: Option<PathBuf>,
    pub rewindpy_path: Option<PathBuf>,
    pub runtime_override: Option<BazelTargetKind>,
    pub extra_jvm_args: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub always_emit_report: bool,
    pub test_command: Vec<String>,
}

/// Optional wrapper behaviour, kept out of [`BazelWrapConfig`] so existing struct-literal
/// callers keep compiling. `Default` is the conservative behaviour.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BazelWrapOptions {
    /// Put (scrubbed, bounded) stdout/stderr excerpts into the capsule. Off by default:
    /// the wrapper can only recognise secrets it knows (`--env` values, sensitive ambient
    /// variables) or that match patterns, and the child's full output is already in Bazel's
    /// `test.log`. When on, `rewind repro` uses the excerpts as the failure signature.
    pub output_excerpts: bool,
    /// Forward the child's stdout to the wrapper's STDERR (used by `--json`, which reserves
    /// stdout for the single JSON report). Under `bazel test` both streams land in test.log.
    pub child_stdout_to_stderr: bool,
    /// Capsule path used when `TEST_UNDECLARED_OUTPUTS_DIR` is not set (outside Bazel).
    pub capsule_out: Option<PathBuf>,
}

/// What the wrapper can honestly say about Rewind's scheduler in the child.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BazelInstrumentation {
    pub runtime: BazelTargetKind,
    pub agent_jar_resolved: bool,
    pub rewindpy_path_resolved: bool,
    /// `confirmed` (agent handshake: every test ran in a session), `partial` (some tests ran
    /// outside a session), `zero_sessions` (agent loaded, no test ran in a session),
    /// `requested_unconfirmed` (flags injected, no handshake read), `not_supported` (runtime
    /// has no working activation path), `passthrough` (unknown runtime, ran unmodified).
    pub scheduler_activation: String,
    pub reason: String,
}

/// Bazel test context recorded in reports and capsules (flattened into both).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BazelTestContext {
    /// `TEST_SHARD_INDEX` (0-based).
    pub shard_index: Option<u32>,
    /// `TEST_TOTAL_SHARDS`.
    pub total_shards: Option<u32>,
    /// `TEST_BRIDGE_TEST_ONLY` (the `--test_filter` Bazel passed to the test).
    pub test_filter: Option<String>,
    /// `TEST_RUN_NUMBER`.
    pub test_run_number: Option<u32>,
}

impl Default for BazelWrapConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            strategy: "pct".to_string(),
            agent_jar: None,
            rewindpy_path: None,
            runtime_override: None,
            extra_jvm_args: Vec::new(),
            extra_env: BTreeMap::new(),
            always_emit_report: false,
            test_command: Vec::new(),
        }
    }
}

/// The private execution plan: what is actually executed, with real environment values.
/// Deliberately not `Serialize`; reports and capsules use [`BazelPublicInvocation`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BazelWrappedInvocation {
    pub target_kind: BazelTargetKind,
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub injected_args: Vec<String>,
    /// JVM (`-Drewind.sessionReport`) and Python (`REWIND_SESSION_REPORT`) targets: where the
    /// runtime writes its per-process session receipt.
    pub session_report: Option<PathBuf>,
}

/// Public, scrubbed view of the executed invocation: what reports and capsules carry.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelPublicInvocation {
    pub target_kind: BazelTargetKind,
    pub program: String,
    pub args: Vec<String>,
    pub injected_args: Vec<String>,
    pub env_keys: Vec<String>,
    /// Wrapper-injected keys carry their (scrubbed) value; user `--env` values are `[REDACTED]`.
    pub env: BTreeMap<String, String>,
}

impl BazelPublicInvocation {
    pub fn from_invocation(
        cfg: &BazelWrapConfig,
        invocation: &BazelWrappedInvocation,
        scrubber: &SecretScrubber,
    ) -> Self {
        let env = invocation
            .env
            .iter()
            .map(|(k, v)| {
                let shown = if cfg.extra_env.contains_key(k) || is_sensitive_name(k) {
                    REDACTED.to_string()
                } else {
                    scrubber.scrub(v)
                };
                (k.clone(), shown)
            })
            .collect();
        Self {
            target_kind: invocation.target_kind,
            program: scrubber.scrub(&invocation.program),
            args: scrubber.scrub_argv(&invocation.args),
            injected_args: scrubber.scrub_argv(&invocation.injected_args),
            env_keys: invocation.env.keys().cloned().collect(),
            env,
        }
    }
}

/// Per-process receipt written by the JVM agent or Python bootstrap at exit (`rewind-session-report/v1`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BazelSessionReport {
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    pub activation_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated: Option<bool>,
    pub sessions_started: u64,
    pub sessions_ended: u64,
    pub status_counts: BTreeMap<String, u64>,
    pub unmanaged_test_starts: u64,
    pub unmanaged_tests: Vec<String>,
    pub integrations: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelProcessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Unix signal that killed the child (then `exit_code` is `128 + signal`).
    #[serde(default)]
    pub termination_signal: Option<i32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelCapsuleV1 {
    pub schema_version: String,
    pub timestamp_utc: String,
    pub test_target: Option<String>,
    pub test_workspace: Option<String>,
    pub runtime: BazelTargetKind,
    pub seed: u64,
    pub strategy: String,
    pub exit_code: i32,
    pub program: String,
    pub args: Vec<String>,
    pub injected_args: Vec<String>,
    pub env_keys: Vec<String>,
    pub redacted_env: BTreeMap<String, String>,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
    pub reproduce_command: String,
    /// Why bazel-wrap refused to report the run as an instrumented success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_signal: Option<i32>,
    #[serde(flatten)]
    pub test_context: BazelTestContext,
    /// Structured (scrubbed) reproduce argv; `reproduceCommand` is its shell rendering.
    #[serde(default)]
    pub reproduce_argv: Vec<String>,
    #[serde(default)]
    pub instrumentation: Option<BazelInstrumentation>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelWrapReport {
    pub target_kind: BazelTargetKind,
    /// Effective exit code: the wrapped test's, or 1 when a passing JVM run is refused.
    pub exit_code: i32,
    pub passed: bool,
    /// Exit code of the wrapped test process itself.
    #[serde(default)]
    pub wrapped_exit_code: i32,
    /// JVM agent or Python bootstrap session receipt (`None` when none was written).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<BazelSessionReport>,
    /// Why a passing JVM run was not accepted as an instrumented success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// Unix signal that killed the wrapped test (exit code is then `128 + signal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_signal: Option<i32>,
    pub capsule_path: Option<PathBuf>,
    /// Where the capsule should end up under `bazel-testlogs`. Inferred from the label and
    /// shard/run variables; the wrapper cannot check it (see `testlogsCapsulePathNote`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testlogs_capsule_path: Option<PathBuf>,
    #[serde(default)]
    pub testlogs_capsule_path_inferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testlogs_capsule_path_note: Option<String>,
    /// `true`/`false`: whether the wrapper itself wrote into `TEST_UNDECLARED_OUTPUTS_DIR`
    /// on a passing run (part of Bazel's cached result). `null`: not measured.
    pub cache_polluted: Option<bool>,
    #[serde(default)]
    pub cache_polluted_reason: String,
    #[serde(flatten)]
    pub test_context: BazelTestContext,
    #[serde(default)]
    pub instrumentation: BazelInstrumentation,
    /// Structured (scrubbed) reproduce argv; never contains `--env` values.
    #[serde(default)]
    pub reproduce_argv: Vec<String>,
    /// Why the reproduce command has the shape it has (e.g. no `TEST_TARGET`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproduce_note: Option<String>,
    /// Scrubbed reproduce command (display rendering of `reproduceArgv`).
    pub reproduce_command: String,
    /// Public, scrubbed view of what was executed (never the private plan).
    pub invocation: BazelPublicInvocation,
}

/// Derive the durable `bazel-testlogs/.../test.outputs/rewind-bazel-capsule.json` path
/// corresponding to a Bazel `TEST_TARGET` label (e.g. `//pkg/sub:target`).
pub fn derive_bazel_testlogs_capsule_path(test_target: Option<&str>) -> Option<PathBuf> {
    derive_bazel_testlogs_capsule_path_for(test_target, None, None)
}

/// Like [`derive_bazel_testlogs_capsule_path`], adding the `shard_<i+1>_of_<n>` directory
/// and `external/<repo>/` for `@repo//pkg:t` labels (`@//` / `@@//` are the main repo).
/// Inferred only: Bazel's actual layout (sibling repository layout, `run_<r>_of_<n>` under
/// `--runs_per_test`, `outputs.zip`) cannot be checked from inside the test.
pub fn derive_bazel_testlogs_capsule_path_for(
    test_target: Option<&str>,
    shard_index: Option<u32>,
    total_shards: Option<u32>,
) -> Option<PathBuf> {
    let raw = test_target?.trim();
    let (repo, rest) = raw.split_once("//")?;
    let repo = repo.trim_start_matches('@');
    let (pkg, name) = match rest.split_once(':') {
        Some((p, n)) if !n.trim().is_empty() => (p.trim(), n.trim()),
        None if !rest.trim().is_empty() => {
            let pkg = rest.trim();
            (pkg, pkg.rsplit('/').next().unwrap_or(pkg))
        }
        _ => return None,
    };
    let mut path = PathBuf::from("bazel-testlogs");
    if !repo.is_empty() {
        path.push("external");
        path.push(repo);
    }
    if !pkg.is_empty() {
        path.push(pkg);
    }
    path.push(name);
    if let (Some(i), Some(n)) = (shard_index, total_shards) {
        if n > 1 {
            path.push(format!("shard_{}_of_{n}", i + 1));
        }
    }
    path.push("test.outputs");
    path.push(BAZEL_CAPSULE_FILENAME);
    Some(path)
}

/// Detect whether a Bazel test command runs on the JVM, Python, or an unknown runtime.
pub fn detect_bazel_target_kind(
    test_command: &[String],
    override_kind: Option<BazelTargetKind>,
) -> BazelTargetKind {
    if let Some(kind) = override_kind {
        if kind != BazelTargetKind::Unknown {
            return kind;
        }
    }

    let Some(program) = test_command.first() else {
        return BazelTargetKind::Unknown;
    };
    if program.trim().is_empty() {
        return BazelTargetKind::Unknown;
    }

    let prog_path = Path::new(program);
    let file_name = prog_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if file_name.ends_with(".jar")
        || file_name.ends_with("_deploy.jar")
        || file_name == "java"
        || file_name == "java.exe"
    {
        return BazelTargetKind::Jvm;
    }

    if file_name.ends_with(".py")
        || file_name.ends_with(".pyz")
        || file_name.starts_with("python")
    {
        return BazelTargetKind::Python;
    }

    if let Some(kind) = sniff_executable_file(prog_path) {
        return kind;
    }

    let sibling_jar = PathBuf::from(format!("{program}.jar"));
    let sibling_deploy_jar = PathBuf::from(format!("{program}_deploy.jar"));
    if sibling_jar.is_file() || sibling_deploy_jar.is_file() {
        return BazelTargetKind::Jvm;
    }

    for arg in &test_command[1..] {
        let lower = arg.to_ascii_lowercase();
        if arg == "-jar"
            || arg == "-cp"
            || arg == "-classpath"
            || lower.ends_with(".jar")
        {
            return BazelTargetKind::Jvm;
        }
        if lower.ends_with(".py") || lower.ends_with(".pyz") {
            return BazelTargetKind::Python;
        }
    }

    BazelTargetKind::Unknown
}

/// Build the wrapped command, injected arguments, and environment for a Bazel test invocation.
pub fn build_bazel_wrap_invocation(
    cfg: &BazelWrapConfig,
    bazel_env: &BazelTestEnv,
) -> Result<BazelWrappedInvocation> {
    if cfg.test_command.is_empty() || cfg.test_command[0].trim().is_empty() {
        bail!("bazel-wrap requires a non-empty test command");
    }

    let target_kind = detect_bazel_target_kind(&cfg.test_command, cfg.runtime_override);

    let original_program = cfg.test_command[0].clone();
    let original_args = cfg.test_command[1..].to_vec();
    let mut program = original_program.clone();
    let mut args = original_args.clone();
    let mut env = BTreeMap::new();
    let mut injected_args = Vec::new();
    let mut session_report = None;

    match target_kind {
        BazelTargetKind::Jvm => {
            // Never inject `-Drewind.active=true` without an agent: the test would run
            // uninstrumented and still be reported as a Rewind run.
            let agent_jar = resolve_agent_jar(cfg)?;
            let report_path = session_report_path(bazel_env);
            let mut jvm_flags = vec![format!("-javaagent:{}", agent_jar.display())];
            jvm_flags.push("-Drewind.active=true".to_string());
            jvm_flags.push(format!("-Drewind.seed={}", cfg.seed));
            jvm_flags.push(format!("-Drewind.strategy={}", cfg.strategy));
            jvm_flags.push(format!("-D{SESSION_REPORT_PROPERTY}={}", report_path.display()));
            session_report = Some(report_path);
            jvm_flags.extend(cfg.extra_jvm_args.iter().cloned());

            let prog_name = Path::new(&original_program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();

            if prog_name.ends_with(".jar") {
                program = "java".to_string();
                let mut wrapped = jvm_flags.clone();
                wrapped.push("-jar".to_string());
                wrapped.push(original_program);
                wrapped.extend(original_args);
                args = wrapped;
                injected_args = jvm_flags;
            } else if prog_name == "java" || prog_name == "java.exe" {
                let mut wrapped = jvm_flags.clone();
                wrapped.extend(original_args);
                args = wrapped;
                injected_args = jvm_flags;
            } else {
                let stub_flags: Vec<String> = jvm_flags
                    .iter()
                    .map(|flag| format!("--jvm_flag={flag}"))
                    .collect();
                let mut wrapped = stub_flags.clone();
                wrapped.extend(original_args);
                args = wrapped;
                injected_args = stub_flags;
                env.insert("REWIND_SEED".to_string(), cfg.seed.to_string());
                env.insert("REWIND_STRATEGY".to_string(), cfg.strategy.clone());
                env.insert("REWIND_ACTIVE".to_string(), "1".to_string());
                env.insert(
                    "REWIND_AGENT_JAR".to_string(),
                    agent_jar.display().to_string(),
                );
            }
        }
        BazelTargetKind::Python => {
            let report_path = session_report_path(bazel_env);
            env.insert("REWINDPY_AUTO_PATCH".to_string(), "1".to_string());
            env.insert("REWIND_SEED".to_string(), cfg.seed.to_string());
            env.insert("REWIND_STRATEGY".to_string(), cfg.strategy.clone());
            env.insert(
                SESSION_REPORT_ENV.to_string(),
                report_path.display().to_string(),
            );
            session_report = Some(report_path);

            if bazel_env.existing_pythonhashseed.is_none() {
                let derived_hash_seed = (cfg.seed % 4_294_967_295).max(1);
                env.insert("PYTHONHASHSEED".to_string(), derived_hash_seed.to_string());
            }

            if let Some(rewindpy_dir) = resolve_rewindpy_path(cfg) {
                let pythonpath = python_bootstrap_pythonpath(
                    &rewindpy_dir,
                    bazel_env.existing_pythonpath.as_deref(),
                );
                env.insert("PYTHONPATH".to_string(), pythonpath);
            }
        }
        BazelTargetKind::Unknown => {}
    }

    for (key, value) in &cfg.extra_env {
        env.insert(key.clone(), value.clone());
    }

    Ok(BazelWrappedInvocation {
        target_kind,
        program,
        args,
        env,
        injected_args,
        session_report,
    })
}

/// Shell-quote one word for display (POSIX single quotes).
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b',' | b'@' | b'+')
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// Render an argv as one shell command line (display only).
pub fn render_shell_command(argv: &[String]) -> String {
    argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// Build the (scrubbed) reproduce argv. Never contains `--env` values: each key becomes
/// `--env KEY=<value of KEY>`. Without `TEST_TARGET` there is no label to hand to
/// `bazel test`, so the direct wrapper command is returned instead (with a note).
fn build_reproduce_argv(
    cfg: &BazelWrapConfig,
    opts: &BazelWrapOptions,
    bazel_env: &BazelTestEnv,
    kind: BazelTargetKind,
    scrubber: &SecretScrubber,
) -> (Vec<String>, Option<String>) {
    let mut inner: Vec<String> = vec!["rewind".into(), "bazel-wrap".into()];
    match kind {
        BazelTargetKind::Jvm => inner.extend(["--runtime".to_string(), "jvm".to_string()]),
        BazelTargetKind::Python => inner.extend(["--runtime".to_string(), "python".to_string()]),
        BazelTargetKind::Unknown => {}
    }
    inner.extend([
        "--seed".into(),
        cfg.seed.to_string(),
        "--strategy".into(),
        scrubber.scrub(&cfg.strategy),
    ]);
    if let Some(ref jar) = cfg.agent_jar {
        inner.extend(["--agent-jar".into(), scrubber.scrub(&jar.display().to_string())]);
    }
    if let Some(ref py) = cfg.rewindpy_path {
        inner.extend(["--rewindpy-path".into(), scrubber.scrub(&py.display().to_string())]);
    }
    for arg in scrubber.scrub_argv(&cfg.extra_jvm_args) {
        inner.push(format!("--jvm-arg={arg}"));
    }
    for key in cfg.extra_env.keys() {
        inner.extend(["--env".into(), format!("{key}=<value of {key}>")]);
    }
    if opts.output_excerpts {
        inner.push("--capture-output".into());
    }
    if cfg.always_emit_report {
        inner.push("--always-emit-report".into());
    }
    inner.push("--".into());

    let mut notes = Vec::new();
    let argv = match bazel_env.test_target.as_deref() {
        Some(label) => {
            let mut argv = vec![
                "bazel".to_string(),
                "test".to_string(),
                scrubber.scrub(label),
                format!("--run_under={}", render_shell_command(&inner)),
            ];
            if let Some(ref filter) = bazel_env.test_bridge_test_only {
                argv.push(format!("--test_filter={}", scrubber.scrub(filter)));
            }
            if let (Some(i), Some(n)) = (bazel_env.test_shard_index, bazel_env.test_total_shards) {
                notes.push(format!(
                    "ran as shard {} of {n}; Bazel cannot select a single shard: rerun all shards or narrow with --test_filter",
                    i + 1
                ));
            }
            if let Some(r) = bazel_env.test_run_number {
                notes.push(format!("ran as run {r} under --runs_per_test"));
            }
            argv
        }
        None => {
            notes.push(
                "TEST_TARGET not set (not running under `bazel test`): no label to reproduce with, \
                 showing the direct wrapper command instead"
                    .to_string(),
            );
            let mut argv = inner;
            argv.extend(scrubber.scrub_argv(&cfg.test_command));
            argv
        }
    };
    if !cfg.extra_env.is_empty() {
        notes.push("--env values are not recorded: fill in each <value of KEY>".to_string());
    }
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    (argv, note)
}

/// Map the runtime and the JVM agent handshake or Python bootstrap receipt to an honest
/// activation status.
fn bazel_instrumentation(
    cfg: &BazelWrapConfig,
    kind: BazelTargetKind,
    requested_handshake: bool,
    sessions: Option<&BazelSessionReport>,
) -> BazelInstrumentation {
    let mut out = BazelInstrumentation {
        runtime: kind,
        ..Default::default()
    };
    let (activation, reason) = match kind {
        BazelTargetKind::Jvm => {
            // build_bazel_wrap_invocation refuses JVM targets without a readable agent jar.
            out.agent_jar_resolved = true;
            match sessions {
                _ if !requested_handshake => (
                    "requested_unconfirmed",
                    "agent flags injected; no session handshake was requested".to_string(),
                ),
                None => (
                    "requested_unconfirmed",
                    "agent flags injected but the agent wrote no session handshake".to_string(),
                ),
                Some(s) if s.sessions_started == 0 => (
                    "zero_sessions",
                    format!(
                        "agent loaded but 0 tests ran inside a Rewind scheduler session ({} unmanaged test starts)",
                        s.unmanaged_test_starts
                    ),
                ),
                Some(s) if s.unmanaged_test_starts > 0 => (
                    "partial",
                    format!(
                        "{} session(s) started, {} test start(s) outside a session",
                        s.sessions_started, s.unmanaged_test_starts
                    ),
                ),
                Some(s) => (
                    "confirmed",
                    format!(
                        "agent handshake: {} session(s) started, {} ended",
                        s.sessions_started, s.sessions_ended
                    ),
                ),
            }
        }
        BazelTargetKind::Python => {
            out.rewindpy_path_resolved = resolve_rewindpy_path(cfg).is_some();
            match sessions {
                _ if !requested_handshake => (
                    "requested_unconfirmed",
                    "REWINDPY_AUTO_PATCH=1 set; no session receipt was requested".to_string(),
                ),
                None => (
                    "requested_unconfirmed",
                    if out.rewindpy_path_resolved {
                        "REWINDPY_AUTO_PATCH=1 set and rewindpy path added to PYTHONPATH, but \
                         rewindpy bootstrap wrote no session receipt"
                            .to_string()
                    } else {
                        "REWINDPY_AUTO_PATCH=1 set, but rewindpy path was not resolved and no \
                         session receipt was written"
                            .to_string()
                    },
                ),
                Some(s) if s.activated == Some(false) => (
                    "requested_unconfirmed",
                    "rewindpy bootstrap receipt reported activated=false".to_string(),
                ),
                Some(s) if s.sessions_started == 0 => (
                    "zero_sessions",
                    format!(
                        "rewindpy bootstrap loaded but 0 sessions started ({} unmanaged test starts)",
                        s.unmanaged_test_starts
                    ),
                ),
                Some(s) if s.unmanaged_test_starts > 0 => (
                    "partial",
                    format!(
                        "rewindpy bootstrap: {} session(s) started, {} test start(s) outside a session",
                        s.sessions_started, s.unmanaged_test_starts
                    ),
                ),
                Some(s) => (
                    "confirmed",
                    format!(
                        "rewindpy bootstrap receipt: {} session(s) started, {} ended",
                        s.sessions_started, s.sessions_ended
                    ),
                ),
            }
        }
        BazelTargetKind::Unknown => (
            "passthrough",
            "runtime not recognised as JVM or Python: the test ran unmodified".to_string(),
        ),
    };
    out.scheduler_activation = activation.to_string();
    out.reason = reason;
    out
}

/// Execute a Bazel-wrapped test invocation using a custom process runner.
pub fn run_bazel_wrap_with<F>(
    cfg: &BazelWrapConfig,
    bazel_env: &BazelTestEnv,
    runner: F,
) -> Result<BazelWrapReport>
where
    F: FnOnce(&BazelWrappedInvocation) -> Result<BazelProcessOutput>,
{
    run_bazel_wrap_with_options(cfg, &BazelWrapOptions::default(), bazel_env, runner)
}

/// [`run_bazel_wrap_with`] with explicit [`BazelWrapOptions`].
pub fn run_bazel_wrap_with_options<F>(
    cfg: &BazelWrapConfig,
    opts: &BazelWrapOptions,
    bazel_env: &BazelTestEnv,
    runner: F,
) -> Result<BazelWrapReport>
where
    F: FnOnce(&BazelWrappedInvocation) -> Result<BazelProcessOutput>,
{
    let mut invocation = build_bazel_wrap_invocation(cfg, bazel_env)?;
    // Outside Bazel (no private TEST_TMPDIR) the session report lives in a fresh 0700
    // directory the wrapper creates itself; `create` fails on an existing path, in which
    // case a new name is drawn.
    let mut private_report_dir = None;
    if bazel_env.test_tmpdir.is_none() {
        let mut attempts = 0;
        while let Some(dir) = invocation.session_report.as_deref().and_then(Path::parent) {
            match create_private_dir(dir) {
                Ok(()) => {
                    private_report_dir = Some(dir.to_path_buf());
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempts < 16 => {
                    attempts += 1;
                    invocation = build_bazel_wrap_invocation(cfg, bazel_env)?;
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e).context(format!(
                        "failed to create private session-report dir {}",
                        dir.display()
                    )));
                }
            }
        }
    }
    let scrubber = SecretScrubber::for_wrap(cfg, bazel_env);
    let public = BazelPublicInvocation::from_invocation(cfg, &invocation, &scrubber);
    if let Some(ref report_path) = invocation.session_report {
        // A stale handshake from an earlier run must never vouch for this one.
        let _ = fs::remove_file(report_path);
    }
    let output = runner(&invocation);
    let sessions = invocation
        .session_report
        .as_deref()
        .and_then(read_session_report);
    if let Some(ref dir) = private_report_dir {
        if let Some(ref report_path) = invocation.session_report {
            let _ = fs::remove_file(report_path);
        }
        let _ = fs::remove_dir(dir);
    }
    let output = output?;
    let refusal = if output.exit_code == 0
        && matches!(
            invocation.target_kind,
            BazelTargetKind::Jvm | BazelTargetKind::Python
        )
        && invocation.session_report.is_some()
    {
        session_refusal(sessions.as_ref())
    } else {
        None
    };
    let passed = output.exit_code == 0 && refusal.is_none();
    let exit_code = if refusal.is_some() { 1 } else { output.exit_code };
    let mut capsule_path = None;

    let test_context = BazelTestContext {
        shard_index: bazel_env.test_shard_index,
        total_shards: bazel_env.test_total_shards,
        test_filter: bazel_env.test_bridge_test_only.as_deref().map(|f| scrubber.scrub(f)),
        test_run_number: bazel_env.test_run_number,
    };
    let instrumentation = bazel_instrumentation(
        cfg,
        invocation.target_kind,
        invocation.session_report.is_some(),
        sessions.as_ref(),
    );
    let (reproduce_argv, reproduce_note) =
        build_reproduce_argv(cfg, opts, bazel_env, invocation.target_kind, &scrubber);
    let reproduce_command = render_shell_command(&reproduce_argv);

    // Inside Bazel the capsule goes to TEST_UNDECLARED_OUTPUTS_DIR; outside, to --capsule-out.
    let undeclared_dir = bazel_env.test_undeclared_outputs_dir.as_deref();
    let capsule_target = undeclared_dir
        .map(|dir| dir.join(BAZEL_CAPSULE_FILENAME))
        .or_else(|| opts.capsule_out.clone());

    if passed && !cfg.always_emit_report {
        if let Some(ref stale_path) = capsule_target {
            // Remove a stale capsule (only ours: an explicit --capsule-out path that holds
            // something else is left alone).
            let ours = undeclared_dir.is_some()
                || fs::read_to_string(stale_path)
                    .map(|s| s.contains(BAZEL_CAPSULE_SCHEMA_VERSION))
                    .unwrap_or(false);
            if ours && stale_path.exists() {
                fs::remove_file(stale_path).with_context(|| {
                    format!(
                        "failed to remove stale Bazel capsule {}",
                        stale_path.display()
                    )
                })?;
            }
        }
    } else if let Some(path) = capsule_target {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| {
                format!("failed to create capsule directory {}", dir.display())
            })?;
        }
        let mut capsule = build_bazel_capsule_v1(
            cfg, opts, bazel_env, &public, &scrubber, &invocation, &output,
        );
        capsule.exit_code = exit_code;
        capsule.refusal = refusal.as_deref().map(|r| scrubber.scrub(r));
        capsule.termination_signal = output.termination_signal;
        capsule.test_context = test_context.clone();
        capsule.reproduce_argv = reproduce_argv.clone();
        capsule.reproduce_command = reproduce_command.clone();
        capsule.instrumentation = Some(instrumentation.clone());
        let json = serde_json::to_string_pretty(&capsule)
            .context("failed to serialize BazelCapsuleV1")?;
        fs::write(&path, format!("{json}\n"))
            .with_context(|| format!("failed to write Bazel capsule {}", path.display()))?;
        capsule_path = Some(path);
    }

    // Only the wrapper's own writes can be evidenced; failing runs are not cached by Bazel.
    let wrote_into_undeclared = capsule_path.is_some() && undeclared_dir.is_some();
    let (cache_polluted, cache_polluted_reason) = if !passed {
        (
            None,
            "not measured: the test did not pass, and Bazel does not reuse failed test results"
                .to_string(),
        )
    } else if wrote_into_undeclared {
        (
            Some(true),
            "--always-emit-report wrote the capsule into TEST_UNDECLARED_OUTPUTS_DIR on a passing \
             run; it becomes part of Bazel's cached test outputs"
                .to_string(),
        )
    } else {
        (
            Some(false),
            "passing run: the wrapper wrote nothing into TEST_UNDECLARED_OUTPUTS_DIR (only the \
             wrapper's own writes are measured, not the test's)"
                .to_string(),
        )
    };

    let in_testlogs = capsule_path.is_some() && undeclared_dir.is_some();
    let testlogs_capsule_path = if in_testlogs {
        derive_bazel_testlogs_capsule_path_for(
            bazel_env.test_target.as_deref(),
            bazel_env.test_shard_index,
            bazel_env.test_total_shards,
        )
        // Derived from the label: scrubbed like the label itself.
        .map(|p| PathBuf::from(scrubber.scrub(&p.to_string_lossy())))
    } else {
        None
    };
    let testlogs_capsule_path_note = testlogs_capsule_path.as_ref().map(|_| {
        let mut note = "inferred from TEST_TARGET and shard variables, not verified; Bazel zips \
                        undeclared outputs into test.outputs/outputs.zip by default \
                        (--zip_undeclared_test_outputs)"
            .to_string();
        if bazel_env.test_run_number.is_some() {
            note.push_str(
                "; under --runs_per_test the run directory (run_<r>_of_<n>) is not included: \
                 Bazel does not export the total run count",
            );
        }
        note
    });

    Ok(BazelWrapReport {
        target_kind: invocation.target_kind,
        exit_code,
        passed,
        wrapped_exit_code: output.exit_code,
        sessions,
        refusal: refusal.as_deref().map(|r| scrubber.scrub(r)),
        termination_signal: output.termination_signal,
        capsule_path,
        testlogs_capsule_path_inferred: testlogs_capsule_path.is_some(),
        testlogs_capsule_path,
        testlogs_capsule_path_note,
        cache_polluted,
        cache_polluted_reason,
        test_context,
        instrumentation,
        reproduce_argv,
        reproduce_note,
        reproduce_command,
        invocation: public,
    })
}

/// Execute a Bazel-wrapped test invocation against the real OS process and environment.
pub fn run_bazel_wrap(cfg: &BazelWrapConfig) -> Result<BazelWrapReport> {
    run_bazel_wrap_with_opts(cfg, &BazelWrapOptions::default())
}

/// [`run_bazel_wrap`] with explicit [`BazelWrapOptions`].
pub fn run_bazel_wrap_with_opts(
    cfg: &BazelWrapConfig,
    opts: &BazelWrapOptions,
) -> Result<BazelWrapReport> {
    let bazel_env = BazelTestEnv::from_env();
    let scrubber = SecretScrubber::for_wrap(cfg, &bazel_env);
    let child_stdout_to_stderr = opts.child_stdout_to_stderr;
    run_bazel_wrap_with_options(cfg, opts, &bazel_env, |invocation| {
        let result = if child_stdout_to_stderr {
            run_streaming(invocation, std::io::stderr(), std::io::stderr(), OUTPUT_TAIL_BYTES)
        } else {
            run_streaming(invocation, std::io::stdout(), std::io::stderr(), OUTPUT_TAIL_BYTES)
        };
        result.with_context(|| {
            format!(
                "failed to run Bazel test command {}",
                scrubber.scrub(&invocation.program)
            )
        })
    })
    .inspect(|report| {
        if let Some(ref why) = report.refusal {
            eprintln!("[rewind] bazel-wrap: {why}");
        }
        if report.target_kind == BazelTargetKind::Python
            && report.instrumentation.scheduler_activation != "confirmed"
        {
            eprintln!(
                "[rewind] bazel-wrap: warning: Python scheduler activation {} ({})",
                report.instrumentation.scheduler_activation, report.instrumentation.reason
            );
        }
    })
}

/// Bytes of each child stream kept (as a tail) for excerpts; output is never buffered whole.
pub const OUTPUT_TAIL_BYTES: usize = 64 * 1024;
/// Maximum time [`run_streaming`] waits for stdout/stderr readers to reach EOF after the child
/// leader exits and its process group is killed (protects against detached descendants that
/// inherited the pipes outside the child's process group).
const STREAM_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

struct SharedStreamState {
    tail: Vec<u8>,
    truncated: bool,
    done: bool,
}

struct StreamCollector {
    state: std::sync::Arc<(std::sync::Mutex<SharedStreamState>, std::sync::Condvar)>,
    stop_forwarding: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cap: usize,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StreamCollector {
    /// Copy `src` to `dst` chunk by chunk as it arrives (flushing each chunk, so a hung test's
    /// output is visible before it is killed) while keeping only the last `cap` bytes.
    /// Write errors on `dst` (e.g. a closed pipe) are ignored so the child never blocks on a full pipe.
    fn spawn<R: Read + Send + 'static, W: std::io::Write + Send + 'static>(
        mut src: R,
        mut dst: W,
        cap: usize,
    ) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Condvar, Mutex};

        let state = Arc::new((
            Mutex::new(SharedStreamState {
                tail: Vec::new(),
                truncated: false,
                done: false,
            }),
            Condvar::new(),
        ));
        let stop_forwarding = Arc::new(AtomicBool::new(false));
        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop_forwarding);
        let handle = std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            let mut dst_ok = true;
            loop {
                match src.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if dst_ok && !stop_bg.load(Ordering::Acquire) {
                            dst_ok = dst.write_all(&chunk[..n]).and_then(|_| dst.flush()).is_ok();
                        }
                        let mut guard = state_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        guard.tail.extend_from_slice(&chunk[..n]);
                        if guard.tail.len() > cap.saturating_mul(2) {
                            let cut = guard.tail.len() - cap;
                            guard.tail.drain(..cut);
                            guard.truncated = true;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let mut guard = state_bg.0.lock().unwrap_or_else(|e| e.into_inner());
            if guard.tail.len() > cap {
                let cut = guard.tail.len() - cap;
                guard.tail.drain(..cut);
                guard.truncated = true;
            }
            guard.done = true;
            state_bg.1.notify_all();
        });
        Self {
            state,
            stop_forwarding,
            cap,
            handle: Some(handle),
        }
    }

    fn finish_until(mut self, deadline: Option<std::time::Instant>) -> (Vec<u8>, bool) {
        use std::sync::atomic::Ordering;

        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.done {
            let Some(dl) = deadline else {
                break;
            };
            let Some(rem) = dl.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let (next_guard, timeout_res) = cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if timeout_res.timed_out() && !guard.done {
                break;
            }
        }
        let finished = guard.done;
        if !finished {
            self.stop_forwarding.store(true, Ordering::Release);
            if guard.tail.len() > self.cap {
                let cut = guard.tail.len() - self.cap;
                guard.tail.drain(..cut);
                guard.truncated = true;
            }
        }
        let res = (guard.tail.clone(), guard.truncated);
        drop(guard);
        if finished {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
        res
    }
}

/// Text of a captured tail. When earlier output was dropped, the first (partial) line is
/// dropped too: it may start in the middle of a secret that known-value scrubbing could then
/// no longer recognise.
fn tail_text(tail: &[u8], truncated: bool) -> String {
    let text = String::from_utf8_lossy(tail);
    if !truncated {
        return text.into_owned();
    }
    let rest = text.split_once('\n').map_or("", |(_, r)| r);
    format!("...[truncated]\n{rest}")
}

/// Map an exit status: a Unix signal N becomes exit `128 + N` (shell convention) and is
/// reported separately.
fn exit_code_of(status: std::process::ExitStatus) -> (i32, Option<i32>) {
    if let Some(code) = status.code() {
        return (code, None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return (128 + sig, Some(sig));
        }
    }
    (1, None)
}

/// Run the private plan with stdin inherited, streaming stdout/stderr concurrently (two
/// reader threads) to `out`/`err` and keeping bounded tails for the capsule excerpts.
pub fn run_streaming<O, E>(
    invocation: &BazelWrappedInvocation,
    out: O,
    err: E,
    tail_cap: usize,
) -> Result<BazelProcessOutput>
where
    O: std::io::Write + Send + 'static,
    E: std::io::Write + Send + 'static,
{
    run_streaming_with_drain_timeout(invocation, out, err, tail_cap, STREAM_DRAIN_TIMEOUT)
}

fn run_streaming_with_drain_timeout<O, E>(
    invocation: &BazelWrappedInvocation,
    out: O,
    err: E,
    tail_cap: usize,
    drain_timeout: std::time::Duration,
) -> Result<BazelProcessOutput>
where
    O: std::io::Write + Send + 'static,
    E: std::io::Write + Send + 'static,
{
    let _sig_guard = crate::runner::SignalCancelGuard::install();
    run_streaming_with_cancel_and_drain_timeout(
        invocation,
        out,
        err,
        tail_cap,
        drain_timeout,
        || crate::runner::SignalCancelGuard::triggered_signal(),
    )
}

fn run_streaming_with_cancel_and_drain_timeout<O, E, C>(
    invocation: &BazelWrappedInvocation,
    out: O,
    err: E,
    tail_cap: usize,
    drain_timeout: std::time::Duration,
    poll_cancel: C,
) -> Result<BazelProcessOutput>
where
    O: std::io::Write + Send + 'static,
    E: std::io::Write + Send + 'static,
    C: FnMut() -> Option<i32>,
{
    use std::process::Stdio;
    let mut cmd = Command::new(&invocation.program);
    cmd.args(&invocation.args)
        .envs(&invocation.env)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn()?;
    let child_out = child.stdout.take().context("child stdout pipe missing")?;
    let child_err = child.stderr.take().context("child stderr pipe missing")?;
    let mut guard = crate::runner::ChildKillGuard::from_group_leader(child);
    let t_out = StreamCollector::spawn(child_out, out, tail_cap);
    let t_err = StreamCollector::spawn(child_err, err, tail_cap);
    let wait_outcome = guard.wait_with_cancel(poll_cancel)?;
    drop(guard);
    let drain_deadline = std::time::Instant::now().checked_add(drain_timeout);
    let (out_tail, out_trunc) = t_out.finish_until(drain_deadline);
    let (err_tail, err_trunc) = t_err.finish_until(drain_deadline);
    let (exit_code, termination_signal) = match wait_outcome {
        crate::runner::CancelWaitOutcome::Exited(status) => exit_code_of(status),
        crate::runner::CancelWaitOutcome::Cancelled(sig) => (128 + sig, Some(sig)),
    };
    Ok(BazelProcessOutput {
        exit_code,
        stdout: tail_text(&out_tail, out_trunc),
        stderr: tail_text(&err_tail, err_trunc),
        termination_signal,
    })
}

/// JVM system property through which bazel-wrap asks the agent for its session handshake.
pub const SESSION_REPORT_PROPERTY: &str = "rewind.sessionReport";
/// Environment variable through which bazel-wrap asks rewindpy bootstrap for its session receipt.
pub const SESSION_REPORT_ENV: &str = "REWIND_SESSION_REPORT";

fn session_report_path(bazel_env: &BazelTestEnv) -> PathBuf {
    match bazel_env.test_tmpdir {
        Some(ref dir) => dir.join("rewind-session-report.json"),
        // Unpredictable directory name; the directory itself is created 0700 (and must not
        // already exist) by `run_bazel_wrap_with_options` before the child starts.
        None => {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            std::env::temp_dir()
                .join(format!("rewind-session-{}-{nanos}", std::process::id()))
                .join("rewind-session-report.json")
        }
    }
}

/// Create one directory (not its parents) private to this user; fails if it exists.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn read_session_report(path: &Path) -> Option<BazelSessionReport> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Decide whether a JVM run that exited 0 may be reported as an instrumented success.
fn session_refusal(report: Option<&BazelSessionReport>) -> Option<String> {
    let Some(report) = report else {
        return Some(
            "refusing to report success: the Rewind agent wrote no session handshake, so the test \
             did not run under Rewind (the -javaagent flag did not take effect)"
                .to_string(),
        );
    };
    if report.unmanaged_test_starts > 0 {
        let sample = report
            .unmanaged_tests
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        return Some(format!(
            "refusing to report success: {} test(s) ran outside a Rewind scheduler session \
             (unsupported runner or integration): {sample}",
            report.unmanaged_test_starts
        ));
    }
    if report.sessions_started == 0 {
        let integrations = report
            .integrations
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!(
            "refusing to report success: 0 tests ran inside a Rewind scheduler session \
             (supported: JUnit 4 ParentRunner runners, JUnit Jupiter, TestNG){}",
            if integrations.is_empty() {
                String::new()
            } else {
                format!("; integrations: {integrations}")
            }
        ));
    }
    None
}

fn non_empty_str(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn sniff_executable_file(path: &Path) -> Option<BazelTargetKind> {
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(STUB_SNIFF_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() {
        return None;
    }

    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next().unwrap_or("");
    if first_line.starts_with("#!") && first_line.to_ascii_lowercase().contains("python") {
        return Some(BazelTargetKind::Python);
    }

    const PYTHON_MARKERS: &[&str] = &[
        "PYTHON_BINARY",
        "rules_python",
        "PYTHONPATH",
        "py_test",
        "zipimport",
    ];
    if PYTHON_MARKERS.iter().any(|marker| text.contains(marker)) {
        return Some(BazelTargetKind::Python);
    }

    const JVM_MARKERS: &[&str] = &[
        "JAVABIN",
        "java_stub_template",
        "JVM_FLAGS",
        "CLASSPATH",
        "exec \"$JAVABIN\"",
        "exec $JAVABIN",
        "java -cp",
        "-classpath",
        "-jar ",
    ];
    if JVM_MARKERS.iter().any(|marker| text.contains(marker)) {
        return Some(BazelTargetKind::Jvm);
    }

    None
}

fn resolve_agent_jar(cfg: &BazelWrapConfig) -> Result<PathBuf> {
    let readable = |p: &Path| p.is_file() && fs::File::open(p).is_ok();
    if let Some(ref jar) = cfg.agent_jar {
        if readable(jar) {
            return Ok(jar.clone());
        }
        bail!(
            "bazel-wrap: --agent-jar {} is not a readable file; point it at rewind-agent-all.jar",
            jar.display()
        );
    }
    if let Some(env_jar) = std::env::var_os("REWIND_AGENT_JAR").filter(|v| !v.is_empty()) {
        let jar = PathBuf::from(env_jar);
        if readable(&jar) {
            return Ok(jar);
        }
        bail!(
            "bazel-wrap: REWIND_AGENT_JAR={} is not a readable file; point it at rewind-agent-all.jar",
            jar.display()
        );
    }
    if let Some(jar) = std::env::var_os("REWIND_HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join("lib").join("rewind-agent-all.jar"))
        .filter(|p| readable(p))
    {
        return Ok(jar);
    }
    bail!(
        "bazel-wrap: no readable rewind-agent-all.jar for this JVM target, so it cannot run under \
         Rewind; pass --agent-jar <path> or set REWIND_AGENT_JAR (or REWIND_HOME containing \
         lib/rewind-agent-all.jar)"
    )
}

fn python_bootstrap_pythonpath(rewindpy_dir: &Path, existing: Option<&str>) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let is_rewindpy_pkg =
        rewindpy_dir.file_name().and_then(|s| s.to_str()) == Some("rewindpy");
    let mut entries: Vec<String> = Vec::new();
    if rewindpy_dir.join("sitecustomize.py").is_file() || is_rewindpy_pkg {
        entries.push(rewindpy_dir.display().to_string());
        if is_rewindpy_pkg {
            if let Some(parent) = rewindpy_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                entries.push(parent.display().to_string());
            }
        }
    } else {
        entries.push(rewindpy_dir.join("rewindpy").display().to_string());
        entries.push(rewindpy_dir.display().to_string());
    }
    if let Some(existing) = existing.filter(|s| !s.trim().is_empty()) {
        entries.push(existing.to_string());
    }
    entries.join(sep)
}

fn resolve_rewindpy_path(cfg: &BazelWrapConfig) -> Option<PathBuf> {
    if let Some(ref path) = cfg.rewindpy_path {
        return Some(path.clone());
    }
    if let Some(env_path) = std::env::var_os("REWINDPY_PATH").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env_path));
    }
    std::env::var_os("REWIND_HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join("python").join("src"))
        .filter(|p| p.is_dir())
}

fn build_bazel_capsule_v1(
    cfg: &BazelWrapConfig,
    opts: &BazelWrapOptions,
    bazel_env: &BazelTestEnv,
    public: &BazelPublicInvocation,
    scrubber: &SecretScrubber,
    _invocation: &BazelWrappedInvocation,
    output: &BazelProcessOutput,
) -> BazelCapsuleV1 {
    // Excerpts are scrubbed BEFORE this truncation so a cut can never split a known secret
    // into an unrecognisable fragment. The TAIL is kept: failures are reported last. (The
    // streaming tail was already cut at a line boundary; multi-line secrets are registered
    // line by line in `SecretScrubber::new` for that case.)
    let excerpt = |text: &str| {
        if opts.output_excerpts {
            excerpt_text(&scrubber.scrub_excerpt(text), EXCERPT_MAX_CHARS)
        } else {
            String::new()
        }
    };
    BazelCapsuleV1 {
        schema_version: BAZEL_CAPSULE_SCHEMA_VERSION.to_string(),
        timestamp_utc: Utc::now().to_rfc3339(),
        test_target: bazel_env.test_target.as_deref().map(|t| scrubber.scrub(t)),
        test_workspace: bazel_env.test_workspace.clone(),
        runtime: public.target_kind,
        seed: cfg.seed,
        strategy: cfg.strategy.clone(),
        exit_code: output.exit_code,
        program: public.program.clone(),
        args: public.args.clone(),
        injected_args: public.injected_args.clone(),
        env_keys: public.env_keys.clone(),
        redacted_env: public.env.clone(),
        stdout_excerpt: excerpt(&output.stdout),
        stderr_excerpt: excerpt(&output.stderr),
        // Filled in by the caller (rendered from the structured reproduce argv).
        reproduce_command: String::new(),
        refusal: None,
        termination_signal: output.termination_signal,
        test_context: BazelTestContext::default(),
        reproduce_argv: Vec::new(),
        instrumentation: None,
    }
}

/// Last `max_chars` characters of `text`, prefixed with a truncation marker when cut.
fn excerpt_text(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let start = text
        .char_indices()
        .nth(total - max_chars)
        .map_or(0, |(i, _)| i);
    format!("...[truncated]\n{}", &text[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn detects_jvm_stub_jar_and_java_binary() {
        let dir = TempDir::new().unwrap();

        let stub_path = dir.path().join("MyJavaTest");
        fs::write(
            &stub_path,
            "#!/bin/bash\n# java_stub_template\nJAVABIN=${JAVABIN:-java}\nexec \"$JAVABIN\" $JVM_FLAGS \"$@\"\n",
        )
        .unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[stub_path.display().to_string()], None),
            BazelTargetKind::Jvm
        );

        assert_eq!(
            detect_bazel_target_kind(&["/tmp/foo_deploy.jar".to_string()], None),
            BazelTargetKind::Jvm
        );
        assert_eq!(
            detect_bazel_target_kind(&["/usr/bin/java".to_string(), "-version".to_string()], None),
            BazelTargetKind::Jvm
        );
    }

    #[test]
    fn detects_python_shebang_rules_python_and_unknown() {
        let dir = TempDir::new().unwrap();

        let shebang_py = dir.path().join("shebang_test");
        fs::write(&shebang_py, "#!/usr/bin/env python3\nimport unittest\n").unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[shebang_py.display().to_string()], None),
            BazelTargetKind::Python
        );

        let rules_py = dir.path().join("bazel_py_stub");
        fs::write(
            &rules_py,
            "#!/bin/sh\n# generated by rules_python\nexport PYTHONPATH=/tmp/runfiles\n",
        )
        .unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[rules_py.display().to_string()], None),
            BazelTargetKind::Python
        );

        let native_bin = dir.path().join("cc_test_bin");
        fs::write(&native_bin, b"\x7fELF\x02\x01\x01\x00native").unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[native_bin.display().to_string()], None),
            BazelTargetKind::Unknown
        );
        assert_eq!(
            detect_bazel_target_kind(
                &[native_bin.display().to_string()],
                Some(BazelTargetKind::Jvm),
            ),
            BazelTargetKind::Jvm
        );
    }

    #[test]
    fn builds_jvm_invocations_for_stub_jar_and_java() {
        let dir = TempDir::new().unwrap();
        let stub_path = dir.path().join("ServiceTest");
        fs::write(&stub_path, "#!/bin/bash\nJAVABIN=java\nexec \"$JAVABIN\" \"$@\"\n").unwrap();

        let agent_jar = dir.path().join("rewind-agent-all.jar");
        fs::write(&agent_jar, b"PK").unwrap();
        let aj = agent_jar.display().to_string();
        let tmpdir = dir.path().join("tmp");
        let report = format!(
            "-Drewind.sessionReport={}",
            tmpdir.join("rewind-session-report.json").display()
        );
        let bazel_env = BazelTestEnv {
            test_target: Some("//pkg:service_test".to_string()),
            test_tmpdir: Some(tmpdir.clone()),
            ..Default::default()
        };

        // (c) Bazel wrapper stub
        let stub_cfg = BazelWrapConfig {
            seed: 42,
            strategy: "pct".to_string(),
            agent_jar: Some(agent_jar.clone()),
            extra_jvm_args: vec!["-Xmx512m".to_string()],
            test_command: vec![
                stub_path.display().to_string(),
                "--test_filter=Foo".to_string(),
            ],
            ..Default::default()
        };
        let stub_inv = build_bazel_wrap_invocation(&stub_cfg, &bazel_env).unwrap();
        assert_eq!(stub_inv.target_kind, BazelTargetKind::Jvm);
        assert_eq!(stub_inv.program, stub_path.display().to_string());
        assert_eq!(
            stub_inv.args,
            vec![
                format!("--jvm_flag=-javaagent:{aj}"),
                "--jvm_flag=-Drewind.active=true".to_string(),
                "--jvm_flag=-Drewind.seed=42".to_string(),
                "--jvm_flag=-Drewind.strategy=pct".to_string(),
                format!("--jvm_flag={report}"),
                "--jvm_flag=-Xmx512m".to_string(),
                "--test_filter=Foo".to_string(),
            ]
        );
        assert_eq!(stub_inv.env.get("REWIND_SEED").map(String::as_str), Some("42"));
        assert_eq!(stub_inv.env.get("REWIND_STRATEGY").map(String::as_str), Some("pct"));
        assert_eq!(stub_inv.env.get("REWIND_ACTIVE").map(String::as_str), Some("1"));
        assert_eq!(
            stub_inv.env.get("REWIND_AGENT_JAR").map(String::as_str),
            Some(aj.as_str())
        );
        assert_eq!(
            stub_inv.session_report,
            Some(tmpdir.join("rewind-session-report.json"))
        );

        // (a) Direct .jar
        let jar_cfg = BazelWrapConfig {
            seed: 7,
            agent_jar: Some(agent_jar.clone()),
            test_command: vec!["/tmp/test_deploy.jar".to_string(), "--fast".to_string()],
            ..Default::default()
        };
        let jar_inv = build_bazel_wrap_invocation(&jar_cfg, &bazel_env).unwrap();
        assert_eq!(jar_inv.program, "java");
        assert_eq!(
            jar_inv.args,
            vec![
                format!("-javaagent:{aj}"),
                "-Drewind.active=true".to_string(),
                "-Drewind.seed=7".to_string(),
                "-Drewind.strategy=pct".to_string(),
                report.clone(),
                "-jar".to_string(),
                "/tmp/test_deploy.jar".to_string(),
                "--fast".to_string(),
            ]
        );

        // (b) Direct java binary
        let java_cfg = BazelWrapConfig {
            seed: 9,
            agent_jar: Some(agent_jar),
            test_command: vec![
                "/usr/bin/java".to_string(),
                "-cp".to_string(),
                "app.jar".to_string(),
                "Main".to_string(),
            ],
            ..Default::default()
        };
        let java_inv = build_bazel_wrap_invocation(&java_cfg, &bazel_env).unwrap();
        assert_eq!(java_inv.program, "/usr/bin/java");
        assert_eq!(
            java_inv.args,
            vec![
                format!("-javaagent:{aj}"),
                "-Drewind.active=true".to_string(),
                "-Drewind.seed=9".to_string(),
                "-Drewind.strategy=pct".to_string(),
                report.clone(),
                "-cp".to_string(),
                "app.jar".to_string(),
                "Main".to_string(),
            ]
        );
    }

    /// A1:FW-04: a JVM target must never get `-Drewind.active=true` without a readable agent jar.
    #[test]
    fn jvm_target_without_readable_agent_jar_is_refused() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing-agent.jar");
        let cfg = BazelWrapConfig {
            agent_jar: Some(missing.clone()),
            test_command: vec!["/tmp/test_deploy.jar".to_string()],
            ..Default::default()
        };
        let err = build_bazel_wrap_invocation(&cfg, &BazelTestEnv::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--agent-jar"), "{err}");
        assert!(err.contains(&missing.display().to_string()), "{err}");

        // A directory is not a readable agent jar either.
        let dir_cfg = BazelWrapConfig {
            agent_jar: Some(dir.path().to_path_buf()),
            ..cfg.clone()
        };
        assert!(build_bazel_wrap_invocation(&dir_cfg, &BazelTestEnv::default()).is_err());

        // Nothing configured at all (only checkable when the ambient env does not supply a jar).
        let ambient = ["REWIND_AGENT_JAR", "REWIND_HOME"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
        if !ambient {
            let none_cfg = BazelWrapConfig {
                agent_jar: None,
                ..cfg.clone()
            };
            let err = build_bazel_wrap_invocation(&none_cfg, &BazelTestEnv::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains("no readable rewind-agent-all.jar"), "{err}");
            assert!(err.contains("REWIND_AGENT_JAR"), "{err}");
        }

        // The refusal is JVM-only: Python targets are unaffected.
        let py_cfg = BazelWrapConfig {
            agent_jar: Some(missing),
            test_command: vec!["/tmp/my_test.py".to_string()],
            ..Default::default()
        };
        assert!(build_bazel_wrap_invocation(&py_cfg, &BazelTestEnv::default()).is_ok());
    }

    fn jvm_handshake_run(
        report_json: Option<&str>,
        exit_code: i32,
    ) -> (BazelWrapReport, TempDir) {
        let dir = TempDir::new().unwrap();
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        fs::write(&agent_jar, b"PK").unwrap();
        let tmpdir = dir.path().join("tmp");
        fs::create_dir_all(&tmpdir).unwrap();
        // A stale handshake from an earlier run must be discarded before the test starts.
        fs::write(
            tmpdir.join("rewind-session-report.json"),
            r#"{"sessionsStarted":9,"sessionsEnded":9}"#,
        )
        .unwrap();
        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(dir.path().join("undeclared")),
            test_target: Some("//pkg:jvm_test".to_string()),
            test_tmpdir: Some(tmpdir),
            ..Default::default()
        };
        let cfg = BazelWrapConfig {
            agent_jar: Some(agent_jar),
            test_command: vec!["/tmp/jvm_test_deploy.jar".to_string()],
            ..Default::default()
        };
        let report = run_bazel_wrap_with(&cfg, &bazel_env, |inv| {
            let path = inv.session_report.as_ref().expect("JVM run requests a handshake");
            assert!(!path.exists(), "stale session report must be removed before the run");
            if let Some(json) = report_json {
                fs::write(path, json).unwrap();
            }
            Ok(BazelProcessOutput {
                exit_code,
                ..Default::default()
            })
        })
        .unwrap();
        (report, dir)
    }

    #[test]
    fn jvm_pass_requires_sessions_in_agent_handshake() {
        let (ok, _d1) = jvm_handshake_run(
            Some(r#"{"schema":"rewind-session-report/v1","sessionsStarted":3,"sessionsEnded":3,"unmanagedTestStarts":0}"#),
            0,
        );
        assert!(ok.passed, "{ok:?}");
        assert_eq!(ok.exit_code, 0);
        assert!(ok.refusal.is_none());
        assert_eq!(ok.sessions.as_ref().map(|s| s.sessions_started), Some(3));
        assert!(ok.capsule_path.is_none());

        // Agent never loaded / never wrote the handshake.
        let (missing, _d2) = jvm_handshake_run(None, 0);
        assert!(!missing.passed);
        assert_eq!(missing.exit_code, 1);
        assert_eq!(missing.wrapped_exit_code, 0);
        assert!(missing.refusal.as_deref().unwrap().contains("no session handshake"));
        let capsule: BazelCapsuleV1 = serde_json::from_str(
            &fs::read_to_string(missing.capsule_path.as_ref().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(capsule.exit_code, 1);
        assert!(capsule.refusal.is_some());

        // Zero sessions (e.g. unsupported framework).
        let (zero, _d3) = jvm_handshake_run(
            Some(r#"{"sessionsStarted":0,"integrations":{"jupiter":"unavailable: x"}}"#),
            0,
        );
        assert!(!zero.passed);
        let why = zero.refusal.unwrap();
        assert!(why.contains("0 tests ran inside a Rewind scheduler session"), "{why}");
        assert!(why.contains("jupiter=unavailable: x"), "{why}");

        // A custom JUnit 4 runner bypassed the managed path.
        let (unmanaged, _d4) = jvm_handshake_run(
            Some(r#"{"sessionsStarted":2,"unmanagedTestStarts":1,"unmanagedTests":["junit4:t(fx.CustomTest)"]}"#),
            0,
        );
        assert!(!unmanaged.passed);
        assert!(unmanaged.refusal.unwrap().contains("junit4:t(fx.CustomTest)"));

        // A failing test is reported as the failure it is, not as a refusal.
        let (failed, _d5) = jvm_handshake_run(None, 3);
        assert!(!failed.passed);
        assert_eq!(failed.exit_code, 3);
        assert!(failed.refusal.is_none());
    }

    #[test]
    fn builds_python_invocation_with_and_without_existing_pythonpath() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let rewindpy = PathBuf::from("/opt/rewind/python/src");
        let expected_base = format!(
            "{}{sep}{}",
            rewindpy.join("rewindpy").display(),
            rewindpy.display()
        );

        let cfg = BazelWrapConfig {
            seed: 0,
            strategy: "pct".to_string(),
            rewindpy_path: Some(rewindpy.clone()),
            test_command: vec!["/tmp/my_test.py".to_string(), "-k".to_string(), "race".to_string()],
            ..Default::default()
        };

        let empty_env = BazelTestEnv::default();
        let inv_empty = build_bazel_wrap_invocation(&cfg, &empty_env).unwrap();
        assert_eq!(inv_empty.target_kind, BazelTargetKind::Python);
        assert_eq!(
            inv_empty.env.get("REWINDPY_AUTO_PATCH").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            inv_empty.env.get("PYTHONPATH").map(String::as_str),
            Some(expected_base.as_str())
        );
        assert_eq!(
            inv_empty.env.get("PYTHONHASHSEED").map(String::as_str),
            Some("1")
        );
        let expected_report = inv_empty
            .session_report
            .as_ref()
            .expect("Python invocation should allocate a session report path")
            .display()
            .to_string();
        assert_eq!(
            inv_empty.env.get(SESSION_REPORT_ENV).map(String::as_str),
            Some(expected_report.as_str())
        );

        let populated_env = BazelTestEnv {
            existing_pythonpath: Some("/runfiles/dep_a:/runfiles/dep_b".to_string()),
            existing_pythonhashseed: Some("99".to_string()),
            ..Default::default()
        };
        let inv_pop = build_bazel_wrap_invocation(&cfg, &populated_env).unwrap();
        assert_eq!(
            inv_pop.env.get("PYTHONPATH").map(String::as_str),
            Some(format!("{expected_base}{sep}/runfiles/dep_a:/runfiles/dep_b").as_str())
        );
        assert!(!inv_pop.env.contains_key("PYTHONHASHSEED"));

        // Passing the `rewindpy` package directory directly must not double `rewindpy/rewindpy`.
        let pkg_cfg = BazelWrapConfig {
            rewindpy_path: Some(rewindpy.join("rewindpy")),
            ..cfg
        };
        let inv_pkg = build_bazel_wrap_invocation(&pkg_cfg, &empty_env).unwrap();
        assert_eq!(
            inv_pkg.env.get("PYTHONPATH").map(String::as_str),
            Some(expected_base.as_str())
        );
    }

    #[test]
    fn pass_run_writes_zero_files_and_removes_stale_capsule() {
        let dir = TempDir::new().unwrap();
        let undeclared_dir = dir.path().join("undeclared");
        fs::create_dir_all(&undeclared_dir).unwrap();
        let stale = undeclared_dir.join(BAZEL_CAPSULE_FILENAME);
        fs::write(&stale, "{}").unwrap();

        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(undeclared_dir.clone()),
            test_target: Some("//pkg:passing_test".to_string()),
            ..Default::default()
        };
        let cfg = BazelWrapConfig {
            seed: 12,
            test_command: vec!["/tmp/passing_test.py".to_string()],
            ..Default::default()
        };

        let report = run_bazel_wrap_with(&cfg, &bazel_env, |inv| {
            let path = inv
                .session_report
                .as_ref()
                .expect("Python run requests a session receipt");
            fs::write(
                path,
                r#"{"schema":"rewind-session-report/v1","runtime":"python","activated":true,"sessionsStarted":1,"sessionsEnded":1}"#,
            )
            .unwrap();
            Ok(BazelProcessOutput {
                exit_code: 0,
                stdout: "OK".to_string(),
                stderr: String::new(),
                termination_signal: None,
            })
        })
        .unwrap();

        assert!(report.passed);
        assert_eq!(report.exit_code, 0);
        assert!(report.capsule_path.is_none());
        assert_eq!(report.cache_polluted, Some(false));
        assert!(!stale.exists());
        assert_eq!(fs::read_dir(&undeclared_dir).unwrap().count(), 0);
    }

    #[test]
    fn fail_run_writes_redacted_capsule_v1_with_reproduce_command() {
        let dir = TempDir::new().unwrap();
        let undeclared_dir = dir.path().join("undeclared");

        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(undeclared_dir.clone()),
            test_target: Some("//pkg:flaky_test".to_string()),
            test_workspace: Some("my_repo".to_string()),
            ..Default::default()
        };

        let mut extra_env = BTreeMap::new();
        extra_env.insert("API_SECRET_TOKEN".to_string(), "super-secret-value".to_string());
        extra_env.insert("PUBLIC_MODE".to_string(), "ci".to_string());

        let agent_jar = dir.path().join("rewind-agent-all.jar");
        fs::write(&agent_jar, b"PK").unwrap();
        let cfg = BazelWrapConfig {
            seed: 1337,
            strategy: "pct".to_string(),
            agent_jar: Some(agent_jar),
            extra_env,
            test_command: vec!["/tmp/flaky_test_deploy.jar".to_string()],
            ..Default::default()
        };

        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 1,
                stdout: "running test".to_string(),
                stderr: "AssertionError: race detected".to_string(),
                termination_signal: None,
            })
        })
        .unwrap();

        assert!(!report.passed);
        assert_eq!(report.exit_code, 1);
        assert_eq!(report.cache_polluted, None, "failing runs are not measured");
        let capsule_path = report.capsule_path.expect("capsule should be emitted on failure");
        assert_eq!(capsule_path, undeclared_dir.join(BAZEL_CAPSULE_FILENAME));

        let raw = fs::read_to_string(&capsule_path).unwrap();
        assert!(!raw.contains("super-secret-value"));

        let parsed: BazelCapsuleV1 = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.schema_version, BAZEL_CAPSULE_SCHEMA_VERSION);
        assert_eq!(parsed.test_target.as_deref(), Some("//pkg:flaky_test"));
        assert_eq!(parsed.test_workspace.as_deref(), Some("my_repo"));
        assert_eq!(parsed.runtime, BazelTargetKind::Jvm);
        assert_eq!(parsed.seed, 1337);
        assert_eq!(parsed.exit_code, 1);
        assert!(parsed.reproduce_command.contains("//pkg:flaky_test"));
        assert!(parsed.reproduce_command.contains("--seed 1337"));
        // User --env values are never written (not even hashed); only keys survive.
        assert_eq!(
            parsed.redacted_env.get("PUBLIC_MODE").map(String::as_str),
            Some(REDACTED)
        );
        assert_eq!(
            parsed.redacted_env.get("API_SECRET_TOKEN").map(String::as_str),
            Some(REDACTED)
        );
        assert!(parsed.env_keys.contains(&"API_SECRET_TOKEN".to_string()));
        assert!(!raw.contains("sha256:"));
    }

    // ---- F-TRUST-02: secret scrubbing ------------------------------------------------

    #[test]
    fn scrubber_redacts_known_values_exactly() {
        let s = SecretScrubber::new([
            ("API_TOKEN", "SENTINEL_s3cr3t_VALUE"),
            ("DB_URL", "postgres://u:SENTINEL_pw@h/db"),
            ("SHORT", "ci"),
        ]);
        assert_eq!(
            s.scrub("x SENTINEL_s3cr3t_VALUE y"),
            "x [REDACTED:API_TOKEN] y"
        );
        assert_eq!(s.scrub("conn postgres://u:SENTINEL_pw@h/db ok"), "conn [REDACTED:DB_URL] ok");
        // The URL password alone is a known value too.
        assert_eq!(s.scrub("pw=SENTINEL_pw"), "pw=[REDACTED:DB_URL]");
        // Short values are not substituted (would redact ordinary words).
        assert_eq!(s.scrub("ci mode"), "ci mode");
        // No match: no allocation.
        assert!(matches!(s.scrub_cow("plain text"), Cow::Borrowed(_)));
    }

    #[test]
    fn scrubber_short_values_by_name_sensitivity() {
        let s = SecretScrubber::new([
            ("API_PIN", "a7Q"),     // 3-char sensitive: substituted
            ("DB_PASS", "x9"),      // 2-char sensitive: too short -> excerpt omitted
            ("BUILD_MODE", "fast1"), // 5-char non-sensitive: left alone
        ]);
        assert_eq!(s.scrub("pin is a7Q ok"), "pin is [REDACTED:API_PIN] ok");
        assert_eq!(s.scrub("mode fast1"), "mode fast1");
        let omitted = s.scrub_excerpt("connecting with x9 now");
        assert!(!omitted.contains("x9"), "{omitted}");
        assert_eq!(
            omitted,
            "[excerpt omitted: value of DB_PASS is too short to scrub reliably]"
        );
        assert_eq!(s.scrub_excerpt("nothing here"), "nothing here");
        assert_eq!(
            s.scrub_argv(&["x9".into(), "x99".into()]),
            vec!["[REDACTED:DB_PASS]", "x99"]
        );
        // Widened name patterns.
        for name in ["DB_PASS", "PGPASSWORD", "API_PIN", "SESSION_ID", "DB_PWD", "REQ_SIGNATURE", "PRIVATE_KEY"] {
            assert!(is_sensitive_name(name), "{name}");
        }
        for name in ["PWD", "OLDPWD", "-Drewind.sessionReport", "REWIND_SESSION_REPORT", "PATH", "HOME"] {
            assert!(!is_sensitive_name(name), "{name}");
        }
        assert_eq!(
            SecretScrubber::default().scrub("--session_id=abc --db-pass=zz"),
            "--session_id=[REDACTED] --db-pass=[REDACTED]"
        );
    }

    #[test]
    fn ambient_short_sensitive_values_are_ignored_explicit_ones_fail_closed() {
        let mut ambient = BTreeMap::new();
        ambient.insert("XDG_SESSION_ID".to_string(), "3".to_string());
        ambient.insert("XDG_SESSION_TYPE".to_string(), "tty".to_string());
        ambient.insert("DB_PASSWORD".to_string(), "hunter2secret".to_string());
        let bazel_env = BazelTestEnv::from_map(&ambient);
        let mut extra_env = BTreeMap::new();
        extra_env.insert("API_PIN".to_string(), "12".to_string());
        let cfg = BazelWrapConfig { extra_env, ..Default::default() };
        let s = SecretScrubber::for_wrap(&cfg, &bazel_env);
        assert_eq!(s.scrub_excerpt("step 3 on tty"), "step 3 on tty");
        assert_eq!(s.scrub_excerpt("pw hunter2secret"), "pw [REDACTED:DB_PASSWORD]");
        assert_eq!(
            s.scrub_excerpt("code 12"),
            "[excerpt omitted: value of API_PIN is too short to scrub reliably]"
        );
    }

    #[test]
    fn free_text_status_lines_are_kept_but_secrets_are_not() {
        let s = SecretScrubber::default();
        for keep in [
            "KeyError: 'missing'",
            "java.security.InvalidKeyException: bad length",
            "javax.security.auth.login.LoginException: denied",
            "org.springframework.security.BadCredentialsException: Bad credentials",
            "TokenMgrError: Lexical error",
            "--- PASS: TestFoo (0.00s)",
            "PASSED: //pkg:t",
        ] {
            assert_eq!(s.scrub(keep), keep);
        }
        for (input, want) in [
            ("password: hunter2", "password: [REDACTED]"),
            ("api_key: abc123", "api_key: [REDACTED]"),
            ("{\"pass\": \"x\"}", "{\"pass\": \"[REDACTED]\"}"),
            ("pass=x", "pass=[REDACTED]"),
            ("--pass x", "--pass [REDACTED]"),
        ] {
            assert_eq!(s.scrub(input), want, "input: {input}");
        }
    }

    #[test]
    fn scrubber_redacts_secret_patterns_best_effort() {
        let s = SecretScrubber::default();
        let cases = [
            ("--password=hunter22", "--password=[REDACTED]"),
            ("--jvm_flag=-Dsome.secret.key=abc123", "--jvm_flag=-Dsome.secret.key=[REDACTED]"),
            ("API_TOKEN=abc def", "API_TOKEN=[REDACTED] def"),
            ("curl https://bob:pa55w0rd@example.com/x", "curl https://bob:[REDACTED]@example.com/x"),
            ("git https://ghp_tok@github.com/o/r", "git https://[REDACTED]@github.com/o/r"),
            ("Authorization: Basic dXNlcjpwYXNz\nnext", "Authorization: [REDACTED]\nnext"),
            ("-H 'Authorization: Bearer abc.def'", "-H 'Authorization: [REDACTED]'"),
            ("sent Bearer eyJhbGciOi rest", "sent Bearer [REDACTED] rest"),
            ("{\"token\": \"t0k3n\"}", "{\"token\": \"[REDACTED]\"}"),
            ("password: letmein", "password: [REDACTED]"),
            ("run --token t0k3nvalue --fast", "run --token [REDACTED] --fast"),
            ("https://example.com/a?api_key=xyz&b=1", "https://example.com/a?api_key=[REDACTED]&b=1"),
        ];
        for (input, want) in cases {
            assert_eq!(s.scrub(input), want, "input: {input}");
        }
        // Harmless strings are untouched.
        for keep in [
            "-Drewind.seed=42",
            "-javaagent:/opt/rewind/rewind-agent-all.jar",
            "--test_filter=Foo",
            "http://host:8080/path",
            "time 12:30",
            "a == b",
        ] {
            assert_eq!(s.scrub(keep), keep);
        }
        assert_eq!(
            s.scrub_argv(&["--password".into(), "hunter22".into(), "--x".into()]),
            vec!["--password", REDACTED, "--x"]
        );
    }

    #[test]
    fn invocation_types_carry_no_secrets_when_serialized() {
        let dir = TempDir::new().unwrap();
        let undeclared_dir = dir.path().join("undeclared");
        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(undeclared_dir.clone()),
            test_target: Some("//demo:test".to_string()),
            sensitive_env: vec![("CI_JOB_TOKEN".into(), "SENTINEL_ambient_tok".into())],
            ..Default::default()
        };
        let mut extra_env = BTreeMap::new();
        extra_env.insert("API_TOKEN".to_string(), "SENTINEL_s3cr3t_VALUE".to_string());
        extra_env.insert("DB_URL".to_string(), "postgres://u:SENTINEL_pw@h/db".to_string());
        let cfg = BazelWrapConfig {
            extra_env,
            runtime_override: None,
            test_command: vec![
                "/nonexistent/demo_test".into(),
                "-c".into(),
                "echo hi".into(),
                "sh".into(),
                "--password=SENTINEL_argpw".into(),
                "--token".into(),
                "SENTINEL_spaced".into(),
            ],
            ..Default::default()
        };
        // Default: no output excerpts in the capsule (the child's own output already lands
        // in Bazel's test.log; the wrapper cannot recognise secrets it was never told about).
        let report = run_bazel_wrap_with(&cfg, &bazel_env, |inv| {
            // The private plan really carries the values to the child.
            assert_eq!(inv.env["API_TOKEN"], "SENTINEL_s3cr3t_VALUE");
            Ok(BazelProcessOutput {
                exit_code: 3,
                stdout: "child out SENTINEL_logged_token\nalso SENTINEL_s3cr3t_VALUE\n".into(),
                stderr: "arg=--password=SENTINEL_argpw\n".into(),
                termination_signal: None,
            })
        })
        .unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("SENTINEL"), "report leaked: {json}");
        let capsule = fs::read_to_string(report.capsule_path.as_ref().unwrap()).unwrap();
        assert!(!capsule.contains("SENTINEL"), "capsule leaked: {capsule}");
        // Old readers (capsule.rs adapter) still parse it.
        let parsed: BazelCapsuleV1 = serde_json::from_str(&capsule).unwrap();
        assert_eq!(parsed.exit_code, 3);
        assert!(parsed.stdout_excerpt.is_empty() && parsed.stderr_excerpt.is_empty());

        // Opt-in excerpts are scrubbed: known values and secret patterns never survive.
        let opts = BazelWrapOptions {
            output_excerpts: true,
            ..Default::default()
        };
        let report = run_bazel_wrap_with_options(&cfg, &opts, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 1,
                stdout: "also SENTINEL_s3cr3t_VALUE\nurl postgres://u:SENTINEL_pw@h/db\n".into(),
                stderr: "arg=--password=SENTINEL_argpw db=SENTINEL_pw amb=SENTINEL_ambient_tok\n\
                         Authorization: Bearer SENTINEL_hdr\n"
                    .into(),
                termination_signal: None,
            })
        })
        .unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("SENTINEL"), "report leaked: {json}");
        let capsule = fs::read_to_string(report.capsule_path.as_ref().unwrap()).unwrap();
        assert!(!capsule.contains("SENTINEL"), "capsule leaked: {capsule}");
        assert!(capsule.contains("also [REDACTED:API_TOKEN]"), "{capsule}");
        assert!(capsule.contains("amb=[REDACTED:CI_JOB_TOKEN]"), "{capsule}");
    }

    #[cfg(unix)]
    #[test]
    fn session_report_fallback_uses_fresh_private_dir_removed_after_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let agent_jar = dir.path().join("rewind-agent-all.jar");
        fs::write(&agent_jar, b"PK").unwrap();
        let cfg = BazelWrapConfig {
            agent_jar: Some(agent_jar),
            test_command: vec!["/tmp/jvm_test_deploy.jar".to_string()],
            ..Default::default()
        };
        let mut seen_dir = None;
        let report = run_bazel_wrap_with(&cfg, &BazelTestEnv::default(), |inv| {
            let path = inv.session_report.clone().expect("JVM run requests a handshake");
            let parent = path.parent().unwrap().to_path_buf();
            let mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", parent.display());
            assert!(parent.starts_with(std::env::temp_dir()));
            fs::write(&path, r#"{"sessionsStarted":1,"sessionsEnded":1}"#).unwrap();
            seen_dir = Some(parent);
            Ok(BazelProcessOutput { exit_code: 0, ..Default::default() })
        })
        .unwrap();
        assert!(report.passed, "{:?}", report.refusal);
        let seen_dir = seen_dir.unwrap();
        assert!(!seen_dir.exists(), "private dir must be removed: {}", seen_dir.display());
        // A pre-existing directory at the drawn name is never reused.
        let taken = std::env::temp_dir().join(format!("rewind-session-taken-{}", std::process::id()));
        fs::create_dir_all(&taken).unwrap();
        let err = create_private_dir(&taken).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        fs::remove_dir(&taken).unwrap();
    }

    #[test]
    fn old_capsule_without_new_fields_still_deserializes() {
        let raw = r#"{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"2026-01-01T00:00:00Z",
            "testTarget":"//a:b","testWorkspace":null,"runtime":"jvm","seed":1,"strategy":"pct",
            "exitCode":1,"program":"java","args":[],"injectedArgs":[],"envKeys":[],
            "redactedEnv":{},"stdoutExcerpt":"","stderrExcerpt":"boom","reproduceCommand":"x"}"#;
        let parsed: BazelCapsuleV1 = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.stderr_excerpt, "boom");
        assert_eq!(parsed.test_context, BazelTestContext::default());
        assert!(parsed.reproduce_argv.is_empty() && parsed.instrumentation.is_none());
    }

    // ---- F-TRUST-06: streaming, exit fidelity, honest fields --------------------------

    fn sh_invocation(script: &str) -> BazelWrappedInvocation {
        BazelWrappedInvocation {
            target_kind: BazelTargetKind::Unknown,
            program: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: BTreeMap::new(),
            injected_args: Vec::new(),
            session_report: None,
        }
    }

    /// Writer that shares what it receives, for asserting on forwarded bytes.
    #[derive(Clone, Default)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Counts forwarded bytes without keeping them.
    #[derive(Clone, Default)]
    struct CountingSink(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl std::io::Write for CountingSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.fetch_add(buf.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn bazel_wrap_streaming_signal_death_maps_to_128_plus_n() {
        let out = run_streaming(
            &sh_invocation("echo before; kill -TERM $$"),
            std::io::sink(),
            std::io::sink(),
            OUTPUT_TAIL_BYTES,
        )
        .unwrap();
        assert_eq!(out.exit_code, 143);
        assert_eq!(out.termination_signal, Some(15));
        assert_eq!(out.stdout, "before\n");

        let plain = run_streaming(&sh_invocation("exit 7"), std::io::sink(), std::io::sink(), 64)
            .unwrap();
        assert_eq!((plain.exit_code, plain.termination_signal), (7, None));
    }

    #[cfg(unix)]
    #[test]
    fn bazel_wrap_streaming_forwards_both_streams_unchanged() {
        let (out_buf, err_buf) = (SharedBuf::default(), SharedBuf::default());
        let out = run_streaming(
            &sh_invocation("for i in 1 2 3; do echo out$i; echo err$i >&2; done"),
            out_buf.clone(),
            err_buf.clone(),
            OUTPUT_TAIL_BYTES,
        )
        .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "out1\nout2\nout3\n");
        assert_eq!(out.stderr, "err1\nerr2\nerr3\n");
        assert_eq!(&*out_buf.0.lock().unwrap(), b"out1\nout2\nout3\n");
        assert_eq!(&*err_buf.0.lock().unwrap(), b"err1\nerr2\nerr3\n");

        // Routed like `--json`: the child's stdout goes to the same sink as its stderr.
        let both = SharedBuf::default();
        run_streaming(&sh_invocation("echo CHILD"), both.clone(), both.clone(), 64).unwrap();
        assert_eq!(&*both.0.lock().unwrap(), b"CHILD\n");
    }

    #[cfg(unix)]
    #[test]
    fn bazel_wrap_streaming_keeps_bounded_tail_of_large_output() {
        let forwarded = CountingSink::default();
        let out = run_streaming(
            &sh_invocation(
                "head -c 3000000 /dev/zero | tr '\\0' 'x'; echo; echo 'partial SENTI'; echo LAST_LINE",
            ),
            forwarded.clone(),
            std::io::sink(),
            4096,
        )
        .unwrap();
        assert_eq!(out.exit_code, 0);
        // Everything was forwarded, only a bounded tail was kept.
        assert!(forwarded.0.load(std::sync::atomic::Ordering::SeqCst) >= 3_000_000);
        assert!(out.stdout.len() <= 4096 + 32, "tail len {}", out.stdout.len());
        assert!(out.stdout.starts_with("...[truncated]\n"), "{}", &out.stdout[..40]);
        assert!(out.stdout.ends_with("partial SENTI\nLAST_LINE\n"));
        assert!(!out.stdout.contains("xxxx\nxxxx"), "first partial line is dropped");
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_06_run_streaming_kills_group_descendants_and_bounds_detached_drain() {
        let start = std::time::Instant::now();
        let out = run_streaming(
            &sh_invocation(
                "sleep 300 >/dev/null 2>&1 & sleep 300 & echo child_ok; echo child_err >&2; exit 0",
            ),
            std::io::sink(),
            std::io::sink(),
            OUTPUT_TAIL_BYTES,
        )
        .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "child_ok\n");
        assert_eq!(out.stderr, "child_err\n");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "run_streaming hung on background descendant: {:?}",
            start.elapsed()
        );

        // Also verify bounded drain when a pipe writer never closes EOF within the deadline
        // (e.g. a descendant that escaped the process group via setsid).
        struct BlockingTailReader {
            sent: bool,
            release: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }
        impl std::io::Read for BlockingTailReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.sent {
                    self.sent = true;
                    let msg = b"captured_before_hang\n";
                    buf[..msg.len()].copy_from_slice(msg);
                    return Ok(msg.len());
                }
                let (lock, cvar) = &*self.release;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cvar.wait(done).unwrap();
                }
                Ok(0)
            }
        }
        let release = std::sync::Arc::new((
            std::sync::Mutex::new(false),
            std::sync::Condvar::new(),
        ));
        let collector = StreamCollector::spawn(
            BlockingTailReader {
                sent: false,
                release: std::sync::Arc::clone(&release),
            },
            std::io::sink(),
            64,
        );
        let drain_start = std::time::Instant::now();
        let (tail, trunc) = collector.finish_until(
            std::time::Instant::now().checked_add(std::time::Duration::from_millis(50)),
        );
        assert!(
            drain_start.elapsed() < std::time::Duration::from_secs(2),
            "bounded drain exceeded limit: {:?}",
            drain_start.elapsed()
        );
        assert_eq!(tail, b"captured_before_hang\n");
        assert!(!trunc);
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
    }

    #[test]
    fn scrubber_multi_line_value_cut_by_the_tail_leaves_no_line() {
        let value = "-----BEGIN SENTINEL KEY-----\r\nMIIEvQ_line_one_aaaa\r\nMIIEvQ_line_two_bbbb\nMIIEvQ_line_three_cc\n-----END SENTINEL KEY-----";
        let s = SecretScrubber::new([("SERVICE_KEY", value)]);
        let lines: Vec<&str> = value.split('\n').map(|l| l.trim_end_matches('\r')).collect();
        let output = format!("before\n{value}\nafter\n");
        let start = output.find(value).unwrap();
        // Every cut that lands inside the value (small cap): no line of it may survive.
        for cut in start + 1..start + value.len() {
            let tail = &output.as_bytes()[cut..];
            let excerpt = s.scrub_excerpt(&tail_text(tail, true));
            for line in &lines {
                assert!(!excerpt.contains(line), "cut {cut}: {line:?} survived in {excerpt:?}");
            }
            assert!(excerpt.ends_with("after\n"), "{excerpt:?}");
        }
    }

    #[test]
    fn bazel_wrap_scrubs_test_target_in_reproduce_argv_and_capsule() {
        let dir = TempDir::new().unwrap();
        let bazel_env = BazelTestEnv::from_map(&BTreeMap::from([
            (
                "TEST_UNDECLARED_OUTPUTS_DIR".to_string(),
                dir.path().join("undecl").display().to_string(),
            ),
            ("TEST_TARGET".to_string(), "//pkg:svc_SENTINELlbl_test".to_string()),
        ]));
        let mut extra_env = BTreeMap::new();
        extra_env.insert("API_TOKEN".to_string(), "SENTINELlbl".to_string());
        let cfg = BazelWrapConfig {
            extra_env,
            test_command: vec!["/nonexistent/native_test".to_string()],
            ..Default::default()
        };
        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| {
            Ok(BazelProcessOutput { exit_code: 1, ..Default::default() })
        })
        .unwrap();
        assert_eq!(report.reproduce_argv[2], "//pkg:svc_[REDACTED:API_TOKEN]_test");
        assert!(!report.reproduce_command.contains("SENTINEL"), "{}", report.reproduce_command);
        let capsule = fs::read_to_string(report.capsule_path.as_ref().unwrap()).unwrap();
        let json = serde_json::to_string(&report).unwrap();
        for s in [&json, &capsule] {
            assert!(!s.contains("SENTINEL"), "{s}");
        }
    }

    #[test]
    fn bazel_wrap_records_shard_filter_run_and_inferred_testlogs_path() {
        let dir = TempDir::new().unwrap();
        let bazel_env = BazelTestEnv::from_map(&BTreeMap::from([
            (
                "TEST_UNDECLARED_OUTPUTS_DIR".to_string(),
                dir.path().join("undecl").display().to_string(),
            ),
            ("TEST_TARGET".to_string(), "@ext_repo//pkg/sub:race_test".to_string()),
            ("TEST_SHARD_INDEX".to_string(), "1".to_string()),
            ("TEST_TOTAL_SHARDS".to_string(), "3".to_string()),
            ("TEST_BRIDGE_TEST_ONLY".to_string(), "FooTest#bar".to_string()),
            ("TEST_RUN_NUMBER".to_string(), "2".to_string()),
        ]));
        let mut extra_env = BTreeMap::new();
        extra_env.insert("API_TOKEN".to_string(), "SENTINEL_tok_value".to_string());
        let cfg = BazelWrapConfig {
            seed: 9,
            extra_env,
            rewindpy_path: Some(PathBuf::from("/opt/rewindpy")),
            runtime_override: Some(BazelTargetKind::Python),
            test_command: vec!["/nonexistent/py_test".to_string()],
            ..Default::default()
        };
        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 143,
                termination_signal: Some(15),
                ..Default::default()
            })
        })
        .unwrap();
        assert_eq!(report.termination_signal, Some(15));
        assert_eq!(report.test_context.shard_index, Some(1));
        assert_eq!(report.test_context.total_shards, Some(3));
        assert_eq!(report.test_context.test_filter.as_deref(), Some("FooTest#bar"));
        assert_eq!(report.test_context.test_run_number, Some(2));
        assert_eq!(
            report.testlogs_capsule_path,
            Some(PathBuf::from(
                "bazel-testlogs/external/ext_repo/pkg/sub/race_test/shard_2_of_3/test.outputs/rewind-bazel-capsule.json"
            ))
        );
        assert!(report.testlogs_capsule_path_inferred);
        assert!(report.testlogs_capsule_path_note.as_deref().unwrap().contains("outputs.zip"));
        // Structured reproduce argv: target, runtime, seed, filter, env KEY placeholder only.
        assert_eq!(&report.reproduce_argv[..3], ["bazel", "test", "@ext_repo//pkg/sub:race_test"]);
        let run_under = &report.reproduce_argv[3];
        assert!(run_under.starts_with("--run_under=rewind bazel-wrap --runtime python --seed 9"), "{run_under}");
        assert!(run_under.contains("--rewindpy-path /opt/rewindpy"), "{run_under}");
        assert!(run_under.contains("'API_TOKEN=<value of API_TOKEN>'"), "{run_under}");
        assert!(report.reproduce_argv.contains(&"--test_filter=FooTest#bar".to_string()));
        assert!(report.reproduce_note.as_deref().unwrap().contains("shard 2 of 3"));
        // Python: receipt was requested, mock runner wrote none.
        assert_eq!(report.instrumentation.scheduler_activation, "requested_unconfirmed");
        assert!(report.instrumentation.rewindpy_path_resolved);
        // Fields reach the capsule and the serialized report; no secret anywhere.
        let capsule = fs::read_to_string(report.capsule_path.as_ref().unwrap()).unwrap();
        let parsed: BazelCapsuleV1 = serde_json::from_str(&capsule).unwrap();
        assert_eq!(parsed.test_context, report.test_context);
        assert_eq!(parsed.termination_signal, Some(15));
        assert_eq!(parsed.reproduce_argv, report.reproduce_argv);
        let json = serde_json::to_string(&report).unwrap();
        for s in [&json, &capsule] {
            assert!(!s.contains("SENTINEL"), "{s}");
            assert!(s.contains("\"shardIndex\":") && s.contains("\"terminationSignal\":"));
        }
    }

    #[test]
    fn bazel_wrap_without_target_never_falls_back_to_all_targets_and_capsule_out_works() {
        let dir = TempDir::new().unwrap();
        let capsule_out = dir.path().join("out").join("capsule.json");
        let cfg = BazelWrapConfig {
            extra_jvm_args: vec!["-Dx=1".to_string()],
            test_command: vec!["/nonexistent/native_test".to_string(), "--flag".to_string()],
            ..Default::default()
        };
        let opts = BazelWrapOptions {
            capsule_out: Some(capsule_out.clone()),
            ..Default::default()
        };
        let report =
            run_bazel_wrap_with_options(&cfg, &opts, &BazelTestEnv::default(), |_| {
                Ok(BazelProcessOutput { exit_code: 2, ..Default::default() })
            })
            .unwrap();
        assert!(!report.reproduce_command.contains("//..."));
        assert_eq!(&report.reproduce_argv[..2], ["rewind", "bazel-wrap"]);
        assert!(report.reproduce_argv.ends_with(&[
            "--".to_string(),
            "/nonexistent/native_test".to_string(),
            "--flag".to_string()
        ]));
        assert!(report.reproduce_note.as_deref().unwrap().contains("TEST_TARGET not set"));
        assert_eq!(report.capsule_path.as_deref(), Some(capsule_out.as_path()));
        assert!(capsule_out.is_file());
        assert!(report.testlogs_capsule_path.is_none() && !report.testlogs_capsule_path_inferred);
        assert_eq!(report.instrumentation.scheduler_activation, "passthrough");
        assert_eq!(report.cache_polluted, None);

        // Passing run: a stale capsule of ours at --capsule-out is removed; nothing written.
        let report =
            run_bazel_wrap_with_options(&cfg, &opts, &BazelTestEnv::default(), |_| {
                Ok(BazelProcessOutput::default())
            })
            .unwrap();
        assert!(report.capsule_path.is_none() && !capsule_out.exists());
        assert_eq!(report.cache_polluted, Some(false));
    }

    #[test]
    fn bazel_wrap_cache_polluted_is_true_only_when_wrapper_wrote_outputs_on_pass() {
        let dir = TempDir::new().unwrap();
        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(dir.path().join("undecl")),
            test_target: Some("//pkg:t".to_string()),
            ..Default::default()
        };
        let cfg = BazelWrapConfig {
            always_emit_report: true,
            test_command: vec!["/nonexistent/native_test".to_string()],
            ..Default::default()
        };
        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| Ok(BazelProcessOutput::default()))
            .unwrap();
        assert!(report.passed);
        assert_eq!(report.cache_polluted, Some(true));
        assert!(report.cache_polluted_reason.contains("TEST_UNDECLARED_OUTPUTS_DIR"));
        assert_eq!(
            report.testlogs_capsule_path,
            derive_bazel_testlogs_capsule_path(Some("//pkg:t"))
        );
    }

    fn python_receipt_run(
        report_json: Option<&str>,
        exit_code: i32,
        with_rewindpy_path: bool,
    ) -> (BazelWrapReport, TempDir) {
        let dir = TempDir::new().unwrap();
        let tmpdir = dir.path().join("tmp");
        fs::create_dir_all(&tmpdir).unwrap();
        // A stale receipt from an earlier run must be discarded before the test starts.
        fs::write(
            tmpdir.join("rewind-session-report.json"),
            r#"{"sessionsStarted":9,"sessionsEnded":9}"#,
        )
        .unwrap();
        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(dir.path().join("undeclared")),
            test_target: Some("//pkg:py_test".to_string()),
            test_tmpdir: Some(tmpdir),
            ..Default::default()
        };
        let cfg = BazelWrapConfig {
            seed: 7,
            strategy: "pct".to_string(),
            rewindpy_path: with_rewindpy_path.then(|| PathBuf::from("/opt/rewind/python/src")),
            test_command: vec!["/tmp/py_test.py".to_string()],
            ..Default::default()
        };
        let report = run_bazel_wrap_with(&cfg, &bazel_env, |inv| {
            let path = inv
                .session_report
                .as_ref()
                .expect("Python run requests a session receipt");
            assert_eq!(
                inv.env.get(SESSION_REPORT_ENV).map(String::as_str),
                Some(path.display().to_string().as_str())
            );
            assert!(!path.exists(), "stale session receipt must be removed before the run");
            if let Some(json) = report_json {
                fs::write(path, json).unwrap();
            }
            Ok(BazelProcessOutput {
                exit_code,
                ..Default::default()
            })
        })
        .unwrap();
        (report, dir)
    }

    #[test]
    fn bazel_wrap_python_instrumentation_follows_bootstrap_receipt() {
        let (ok, _d1) = python_receipt_run(
            Some(
                r#"{"schema":"rewind-session-report/v1","runtime":"python","activationRequested":true,"activated":true,"seed":7,"strategy":"pct","sessionsStarted":1,"sessionsEnded":1,"statusCounts":{"pass":1},"unmanagedTestStarts":0,"unmanagedTests":[],"integrations":{"rewindpyBootstrap":"completed"}}"#,
            ),
            0,
            true,
        );
        assert!(ok.passed, "{ok:?}");
        assert_eq!(ok.exit_code, 0);
        assert!(ok.refusal.is_none());
        assert_eq!(ok.instrumentation.scheduler_activation, "confirmed");
        assert!(ok.instrumentation.rewindpy_path_resolved);
        let sessions = ok.sessions.as_ref().expect("bootstrap receipt should be parsed");
        assert_eq!(sessions.sessions_started, 1);
        assert_eq!(sessions.runtime.as_deref(), Some("python"));
        assert_eq!(sessions.activated, Some(true));
        let shown_report = ok
            .invocation
            .env
            .get(SESSION_REPORT_ENV)
            .expect("REWIND_SESSION_REPORT should be present in public invocation env");
        assert_ne!(shown_report, REDACTED);
        assert!(!shown_report.contains("[REDACTED"), "{shown_report}");
        assert!(
            shown_report.ends_with("rewind-session-report.json"),
            "{shown_report}"
        );

        let (missing, _d2) = python_receipt_run(None, 0, true);
        assert!(!missing.passed);
        assert_eq!(missing.exit_code, 1);
        assert_eq!(missing.wrapped_exit_code, 0);
        assert!(missing.refusal.is_some());
        assert!(missing.sessions.is_none());
        assert_eq!(
            missing.instrumentation.scheduler_activation,
            "requested_unconfirmed"
        );

        let (inactive, _d3) = python_receipt_run(
            Some(
                r#"{"schema":"rewind-session-report/v1","runtime":"python","activationRequested":true,"activated":false,"sessionsStarted":0,"sessionsEnded":0}"#,
            ),
            0,
            true,
        );
        assert_eq!(
            inactive.instrumentation.scheduler_activation,
            "requested_unconfirmed"
        );

        let (zero, _d4) = python_receipt_run(
            Some(
                r#"{"schema":"rewind-session-report/v1","runtime":"python","activated":true,"sessionsStarted":0,"sessionsEnded":0}"#,
            ),
            0,
            false,
        );
        assert_eq!(zero.instrumentation.scheduler_activation, "zero_sessions");

        let (partial, _d5) = python_receipt_run(
            Some(
                r#"{"schema":"rewind-session-report/v1","runtime":"python","activated":true,"sessionsStarted":1,"sessionsEnded":1,"unmanagedTestStarts":2}"#,
            ),
            0,
            true,
        );
        assert_eq!(partial.instrumentation.scheduler_activation, "partial");
    }

    #[test]
    fn bazel_wrap_jvm_instrumentation_follows_agent_handshake() {
        let (ok, _d1) = jvm_handshake_run(
            Some(r#"{"schema":"rewind-session-report/v1","sessionsStarted":2,"sessionsEnded":2}"#),
            0,
        );
        assert_eq!(ok.instrumentation.scheduler_activation, "confirmed");
        assert!(ok.instrumentation.agent_jar_resolved);
        let (zero, _d2) = jvm_handshake_run(Some(r#"{"sessionsStarted":0}"#), 0);
        assert_eq!(zero.instrumentation.scheduler_activation, "zero_sessions");
        let (none, _d3) = jvm_handshake_run(None, 1);
        assert_eq!(none.instrumentation.scheduler_activation, "requested_unconfirmed");
        let (partial, _d4) =
            jvm_handshake_run(Some(r#"{"sessionsStarted":1,"unmanagedTestStarts":2}"#), 1);
        assert_eq!(partial.instrumentation.scheduler_activation, "partial");
    }

    #[test]
    fn python_target_with_missing_session_report_is_refused() {
        let (missing, _d1) = python_receipt_run(None, 0, true);
        assert!(!missing.passed);
        assert_eq!(missing.exit_code, 1);
        assert_eq!(missing.wrapped_exit_code, 0);
        assert!(missing.refusal.is_some());
        assert!(missing.capsule_path.is_some());

        let (ok, _d2) = python_receipt_run(
            Some(
                r#"{"schema":"rewind-session-report/v1","runtime":"python","activationRequested":true,"activated":true,"seed":7,"strategy":"pct","sessionsStarted":1,"sessionsEnded":1,"statusCounts":{"pass":1},"unmanagedTestStarts":0,"unmanagedTests":[]}"#,
            ),
            0,
            true,
        );
        assert!(ok.passed, "{:?}", ok.refusal);
        assert_eq!(ok.exit_code, 0);
        assert!(ok.refusal.is_none());
        assert!(ok.capsule_path.is_none());
    }

    #[test]
    fn scrubber_from_ambient_env_and_gradle_p_properties() {
        struct EnvGuard {
            key: &'static str,
            prev: Option<String>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.prev.as_deref() {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
        let key = "REWIND_TEST_AMBIENT_API_TOKEN";
        let _guard = EnvGuard {
            key,
            prev: std::env::var(key).ok(),
        };
        std::env::set_var(key, "SENTINEL_ambient_secret_987");

        let s = SecretScrubber::from_ambient_env();
        let argv = vec![
            "./gradlew".to_string(),
            "test".to_string(),
            "-PapiToken=supersecret".to_string(),
            "-Psigning.password=pw123".to_string(),
            "-PmavenPassword=xyz".to_string(),
            "-Pversion=1.2.3".to_string(),
            "-Daws.secretAccessKey=aws_secret_val".to_string(),
            "-Drewind.seed=42".to_string(),
            "https://alice:url_pass@example.com/repo".to_string(),
            "Bearer eyJhbGciOi.payload.sig".to_string(),
            "SENTINEL_ambient_secret_987".to_string(),
        ];
        assert_eq!(
            s.scrub_argv(&argv),
            vec![
                "./gradlew",
                "test",
                "-PapiToken=[REDACTED]",
                "-Psigning.password=[REDACTED]",
                "-PmavenPassword=[REDACTED]",
                "-Pversion=1.2.3",
                "-Daws.secretAccessKey=[REDACTED]",
                "-Drewind.seed=42",
                "https://alice:[REDACTED]@example.com/repo",
                "Bearer [REDACTED]",
                "[REDACTED:REWIND_TEST_AMBIENT_API_TOKEN]",
            ]
        );

        let text = "cmd -PapiToken=supersecret -Psigning.password=pw123 -PmavenPassword=xyz \
                    -Daws.secretAccessKey=aws_secret_val https://alice:url_pass@example.com/repo \
                    Bearer eyJhbGciOi.payload.sig SENTINEL_ambient_secret_987";
        assert_eq!(
            s.scrub(text),
            "cmd -PapiToken=[REDACTED] -Psigning.password=[REDACTED] -PmavenPassword=[REDACTED] \
             -Daws.secretAccessKey=[REDACTED] https://alice:[REDACTED]@example.com/repo \
             Bearer [REDACTED] [REDACTED:REWIND_TEST_AMBIENT_API_TOKEN]"
        );
    }

    #[test]
    fn bazel_wrap_testlogs_path_label_forms() {
        let p = |t: &str, i, n| {
            derive_bazel_testlogs_capsule_path_for(Some(t), i, n)
                .map(|p| p.display().to_string())
        };
        let tail = "test.outputs/rewind-bazel-capsule.json";
        assert_eq!(p("//a/b:t", None, None).unwrap(), format!("bazel-testlogs/a/b/t/{tail}"));
        assert_eq!(p("@//a:t", None, None).unwrap(), format!("bazel-testlogs/a/t/{tail}"));
        assert_eq!(p("@@//a:t", None, None).unwrap(), format!("bazel-testlogs/a/t/{tail}"));
        assert_eq!(
            p("@@rules_x+//a:t", Some(0), Some(2)).unwrap(),
            format!("bazel-testlogs/external/rules_x+/a/t/shard_1_of_2/{tail}")
        );
        assert_eq!(p("//a/t", None, None).unwrap(), format!("bazel-testlogs/a/t/t/{tail}"));
        assert_eq!(p("//a:t", Some(0), Some(1)).unwrap(), format!("bazel-testlogs/a/t/{tail}"));
        assert_eq!(p("no-label", None, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_13_run_streaming_with_cancel_kills_child_group_and_returns_signal_exit() {
        let dir = crate::verify_cache::TempDirGuard::new("bazel-wrap-cancel").unwrap();
        let pid_file = dir.path().join("child.pid");
        let inv = BazelWrappedInvocation {
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("sleep 300 &\necho $! > \"{}\"\nwait\n", pid_file.display()),
            ],
            env: BTreeMap::new(),
            injected_args: Vec::new(),
            session_report: None,
            target_kind: BazelTargetKind::Unknown,
        };
        let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let trigger_ref = std::sync::Arc::clone(&cancel_flag);
        let pid_watch = pid_file.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !pid_watch.is_file() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            trigger_ref.store(15, std::sync::atomic::Ordering::SeqCst);
        });

        let out = run_streaming_with_cancel_and_drain_timeout(
            &inv,
            std::io::sink(),
            std::io::sink(),
            4096,
            std::time::Duration::from_millis(200),
            || {
                let s = cancel_flag.load(std::sync::atomic::Ordering::SeqCst);
                (s != 0).then_some(s)
            },
        )
        .unwrap();
        assert_eq!(out.exit_code, 143);
        assert_eq!(out.termination_signal, Some(15));
        let bg_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        assert!(!bg_pid.is_empty());
        let check = Command::new("kill").args(["-0", &bg_pid]).status().unwrap();
        assert!(!check.success(), "background process {bg_pid} must be terminated");
    }
}
