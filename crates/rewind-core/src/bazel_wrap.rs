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
/// directory and bazel-wrap's own session-report property).
const NON_SECRET_NAMES: &[&str] = &["pwd", "oldpwd", "rewind.sessionreport"];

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
///    `-Dsome.secret.key=…`, `key=value` / `"key": "value"` pairs whose key looks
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

    // key=value, key: value, "key": "value", -Dsome.secret.key=value, --password=value.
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
    pub reproduce_command: String,
    /// JVM targets: where the agent writes its per-process session handshake (`-Drewind.sessionReport`).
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

/// Per-process handshake written by the JVM agent at exit (`rewind-session-report/v1`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BazelSessionReport {
    pub schema: String,
    pub activation_requested: bool,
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
    /// JVM targets: the agent's session handshake (`None` when the agent never wrote one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<BazelSessionReport>,
    /// Why a passing JVM run was not accepted as an instrumented success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    pub capsule_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testlogs_capsule_path: Option<PathBuf>,
    pub cache_polluted: bool,
    /// Scrubbed reproduce command (display only).
    pub reproduce_command: String,
    /// Public, scrubbed view of what was executed (never the private plan).
    pub invocation: BazelPublicInvocation,
}

/// Derive the durable `bazel-testlogs/.../test.outputs/rewind-bazel-capsule.json` path
/// corresponding to a Bazel `TEST_TARGET` label (e.g. `//pkg/sub:target`).
pub fn derive_bazel_testlogs_capsule_path(test_target: Option<&str>) -> Option<PathBuf> {
    let raw = test_target?.trim();
    let stripped = raw.strip_prefix("//").or_else(|| raw.split_once("//").map(|(_, r)| r))?;
    let (pkg, name) = match stripped.split_once(':') {
        Some((p, n)) if !n.trim().is_empty() => (p.trim(), n.trim()),
        _ => return None,
    };
    let mut path = PathBuf::from("bazel-testlogs");
    if !pkg.is_empty() {
        path.push(pkg);
    }
    path.push(name);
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
    let target_label = bazel_env.test_target.as_deref().unwrap_or("//...");
    let agent_flag = cfg
        .agent_jar
        .as_ref()
        .map(|p| format!(" --agent-jar {}", p.display()))
        .unwrap_or_default();
    let reproduce_command = format!(
        "bazel test {target_label} --run_under=\"rewind bazel-wrap{agent_flag} --seed {} --strategy {} --\"",
        cfg.seed, cfg.strategy
    );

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
            env.insert("REWINDPY_AUTO_PATCH".to_string(), "1".to_string());
            env.insert("REWIND_SEED".to_string(), cfg.seed.to_string());
            env.insert("REWIND_STRATEGY".to_string(), cfg.strategy.clone());

            if bazel_env.existing_pythonhashseed.is_none() {
                let derived_hash_seed = (cfg.seed % 4_294_967_295).max(1);
                env.insert("PYTHONHASHSEED".to_string(), derived_hash_seed.to_string());
            }

            if let Some(rewindpy_dir) = resolve_rewindpy_path(cfg) {
                let sep = if cfg!(windows) { ";" } else { ":" };
                let pythonpath = match bazel_env.existing_pythonpath.as_deref() {
                    Some(existing) if !existing.trim().is_empty() => {
                        format!("{}{sep}{existing}", rewindpy_dir.display())
                    }
                    _ => rewindpy_dir.display().to_string(),
                };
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
        reproduce_command,
        session_report,
    })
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
    let refusal = if output.exit_code == 0 && invocation.session_report.is_some() {
        session_refusal(sessions.as_ref())
    } else {
        None
    };
    let passed = output.exit_code == 0 && refusal.is_none();
    let exit_code = if refusal.is_some() { 1 } else { output.exit_code };
    let mut capsule_path = None;

    if passed && !cfg.always_emit_report {
        if let Some(ref dir) = bazel_env.test_undeclared_outputs_dir {
            let stale_path = dir.join(BAZEL_CAPSULE_FILENAME);
            if stale_path.exists() {
                fs::remove_file(&stale_path).with_context(|| {
                    format!(
                        "failed to remove stale Bazel capsule {}",
                        stale_path.display()
                    )
                })?;
            }
        }
    } else if let Some(ref dir) = bazel_env.test_undeclared_outputs_dir {
        fs::create_dir_all(dir).with_context(|| {
            format!(
                "failed to create TEST_UNDECLARED_OUTPUTS_DIR {}",
                dir.display()
            )
        })?;
        let mut capsule = build_bazel_capsule_v1(
            cfg, opts, bazel_env, &public, &scrubber, &invocation, &output,
        );
        capsule.exit_code = exit_code;
        capsule.refusal = refusal.as_deref().map(|r| scrubber.scrub(r));
        let path = dir.join(BAZEL_CAPSULE_FILENAME);
        let json = serde_json::to_string_pretty(&capsule)
            .context("failed to serialize BazelCapsuleV1")?;
        fs::write(&path, format!("{json}\n"))
            .with_context(|| format!("failed to write Bazel capsule {}", path.display()))?;
        capsule_path = Some(path);
    }

    let testlogs_capsule_path = if capsule_path.is_some() {
        derive_bazel_testlogs_capsule_path(bazel_env.test_target.as_deref())
    } else {
        None
    };

    Ok(BazelWrapReport {
        target_kind: invocation.target_kind,
        exit_code,
        passed,
        wrapped_exit_code: output.exit_code,
        sessions,
        refusal: refusal.as_deref().map(|r| scrubber.scrub(r)),
        capsule_path,
        testlogs_capsule_path,
        cache_polluted: false,
        reproduce_command: scrubber.scrub(&invocation.reproduce_command),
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
    run_bazel_wrap_with_options(cfg, opts, &bazel_env, |invocation| {
        let output = Command::new(&invocation.program)
            .args(&invocation.args)
            .envs(&invocation.env)
            .output()
            .with_context(|| {
                format!(
                    "failed to spawn Bazel test command {}",
                    scrubber.scrub(&invocation.program)
                )
            })?;

        let _ = std::io::Write::write_all(&mut std::io::stdout(), &output.stdout);
        let _ = std::io::Write::write_all(&mut std::io::stderr(), &output.stderr);

        Ok(BazelProcessOutput {
            exit_code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    })
    .inspect(|report| {
        if let Some(ref why) = report.refusal {
            eprintln!("[rewind] bazel-wrap: {why}");
        }
    })
}

/// JVM system property through which bazel-wrap asks the agent for its session handshake.
pub const SESSION_REPORT_PROPERTY: &str = "rewind.sessionReport";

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
    invocation: &BazelWrappedInvocation,
    output: &BazelProcessOutput,
) -> BazelCapsuleV1 {
    // Excerpts are scrubbed BEFORE truncation so a cut can never split a known secret
    // into an unrecognisable fragment.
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
        test_target: bazel_env.test_target.clone(),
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
        reproduce_command: scrubber.scrub(&invocation.reproduce_command),
        refusal: None,
    }
}

fn excerpt_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}\n...[truncated]")
    } else {
        collected
    }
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
            Some("/opt/rewind/python/src")
        );
        assert_eq!(
            inv_empty.env.get("PYTHONHASHSEED").map(String::as_str),
            Some("1")
        );

        let populated_env = BazelTestEnv {
            existing_pythonpath: Some("/runfiles/dep_a:/runfiles/dep_b".to_string()),
            existing_pythonhashseed: Some("99".to_string()),
            ..Default::default()
        };
        let inv_pop = build_bazel_wrap_invocation(&cfg, &populated_env).unwrap();
        assert_eq!(
            inv_pop.env.get("PYTHONPATH").map(String::as_str),
            Some(format!("/opt/rewind/python/src{sep}/runfiles/dep_a:/runfiles/dep_b").as_str())
        );
        assert!(!inv_pop.env.contains_key("PYTHONHASHSEED"));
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

        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 0,
                stdout: "OK".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert_eq!(report.exit_code, 0);
        assert!(report.capsule_path.is_none());
        assert!(!report.cache_polluted);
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
            })
        })
        .unwrap();

        assert!(!report.passed);
        assert_eq!(report.exit_code, 1);
        assert!(!report.cache_polluted);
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
        for name in ["PWD", "OLDPWD", "-Drewind.sessionReport", "PATH", "HOME"] {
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
        let opts = BazelWrapOptions { output_excerpts: true };
        let report = run_bazel_wrap_with_options(&cfg, &opts, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 1,
                stdout: "also SENTINEL_s3cr3t_VALUE\nurl postgres://u:SENTINEL_pw@h/db\n".into(),
                stderr: "arg=--password=SENTINEL_argpw db=SENTINEL_pw amb=SENTINEL_ambient_tok\n\
                         Authorization: Bearer SENTINEL_hdr\n"
                    .into(),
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
    }
}
