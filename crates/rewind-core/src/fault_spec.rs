//! Versioned fault injection specification (`rewind-fault-spec/v1`), inline CLI parser,
//! deterministic matching, and automatic trace/capsule fault rule extraction.

use crate::capsule::CapsuleV1;
use anyhow::{bail, Context, Result};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;

pub const FAULT_SPEC_SCHEMA_VERSION: &str = "rewind-fault-spec/v1";
const DEFAULT_EXTRACTED_DELAY_MS: u64 = 5_000;

fn default_fault_spec_schema_version() -> String {
    FAULT_SPEC_SCHEMA_VERSION.to_string()
}

/// Network/RPC boundary targeted by a fault injection rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultBoundary {
    Http,
    Grpc,
    Socket,
    Any,
}

impl FaultBoundary {
    /// Canonical `snake_case` name for this boundary.
    pub fn as_str(self) -> &'static str {
        match self {
            FaultBoundary::Http => "http",
            FaultBoundary::Grpc => "grpc",
            FaultBoundary::Socket => "socket",
            FaultBoundary::Any => "any",
        }
    }

    /// Parse a boundary name (case-insensitive).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "http" => Some(FaultBoundary::Http),
            "grpc" => Some(FaultBoundary::Grpc),
            "socket" => Some(FaultBoundary::Socket),
            "any" | "*" => Some(FaultBoundary::Any),
            _ => None,
        }
    }
}

impl fmt::Display for FaultBoundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fault action to inject when a `FaultRule` matches.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum FaultAction {
    StreamReset,
    ProtocolError,
    StatusCode { code: String },
    DelayMs { delay_ms: u64 },
    ConnectionRefused,
}

impl FaultAction {
    /// Format this action in inline CLI shorthand syntax.
    pub fn to_inline_string(&self) -> String {
        match self {
            FaultAction::StreamReset => "stream_reset".to_string(),
            FaultAction::ProtocolError => "protocol_error".to_string(),
            FaultAction::StatusCode { code } => format!("status_code:{code}"),
            FaultAction::DelayMs { delay_ms } => format!("delay_ms:{delay_ms}"),
            FaultAction::ConnectionRefused => "connection_refused".to_string(),
        }
    }

    /// Parse an inline fault action string (e.g. `"stream_reset"`, `"rst_stream"`,
    /// `"status_code:503"`, `"status_code:UNAVAILABLE"`, `"delay_ms:250"`).
    pub fn parse_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!("fault action must not be empty");
        }
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "stream_reset" | "rst_stream" | "stream-reset" | "rst-stream" => {
                return Ok(FaultAction::StreamReset);
            }
            "protocol_error" | "protocol-error" => {
                return Ok(FaultAction::ProtocolError);
            }
            "connection_refused" | "connection-refused" | "econnrefused" => {
                return Ok(FaultAction::ConnectionRefused);
            }
            _ => {}
        }

        if let Some((prefix, rest)) = trimmed.split_once(':') {
            let prefix_lower = prefix.trim().to_ascii_lowercase();
            let val = rest.trim();
            match prefix_lower.as_str() {
                "status_code" | "status-code" | "status" => {
                    if val.is_empty() {
                        bail!("status_code action requires a non-empty code");
                    }
                    return Ok(FaultAction::StatusCode {
                        code: val.to_string(),
                    });
                }
                "delay_ms" | "delay-ms" | "delay" => {
                    let delay_ms = val
                        .parse::<u64>()
                        .with_context(|| format!("invalid delay_ms value '{val}'"))?;
                    return Ok(FaultAction::DelayMs { delay_ms });
                }
                _ => {}
            }
        }

        bail!("unsupported fault action '{trimmed}'")
    }

    fn validate(&self) -> Result<()> {
        if let FaultAction::StatusCode { code } = self {
            if code.trim().is_empty() {
                bail!("fault action status_code must not be empty");
            }
        }
        Ok(())
    }
}

impl fmt::Display for FaultAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_inline_string())
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FaultActionSerialize<'a> {
    StreamReset,
    ProtocolError,
    StatusCode {
        code: &'a str,
    },
    DelayMs {
        #[serde(rename = "delayMs")]
        delay_ms: u64,
    },
    ConnectionRefused,
}

impl Serialize for FaultAction {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let repr = match self {
            FaultAction::StreamReset => FaultActionSerialize::StreamReset,
            FaultAction::ProtocolError => FaultActionSerialize::ProtocolError,
            FaultAction::StatusCode { code } => FaultActionSerialize::StatusCode { code },
            FaultAction::DelayMs { delay_ms } => FaultActionSerialize::DelayMs {
                delay_ms: *delay_ms,
            },
            FaultAction::ConnectionRefused => FaultActionSerialize::ConnectionRefused,
        };
        repr.serialize(serializer)
    }
}

enum CodeScalar {
    Str(String),
    U64(u64),
    I64(i64),
}

impl CodeScalar {
    fn into_string(self) -> std::result::Result<String, &'static str> {
        match self {
            CodeScalar::Str(s) => {
                let t = s.trim().to_string();
                if t.is_empty() {
                    Err("status_code 'code' must not be empty")
                } else {
                    Ok(t)
                }
            }
            CodeScalar::U64(n) => Ok(n.to_string()),
            CodeScalar::I64(n) => Ok(n.to_string()),
        }
    }
}

impl<'de> Deserialize<'de> for CodeScalar {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct CodeVisitor;
        impl<'de> Visitor<'de> for CodeVisitor {
            type Value = CodeScalar;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a status code string or integer")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(CodeScalar::Str(v.to_string()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(CodeScalar::Str(v))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(CodeScalar::U64(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(CodeScalar::I64(v))
            }
        }
        deserializer.deserialize_any(CodeVisitor)
    }
}

impl<'de> Deserialize<'de> for FaultAction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct FaultActionVisitor;

        impl<'de> Visitor<'de> for FaultActionVisitor {
            type Value = FaultAction;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a fault action shorthand string or tagged JSON object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                FaultAction::parse_str(v).map_err(de::Error::custom)
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut kind: Option<String> = None;
                let mut code: Option<CodeScalar> = None;
                let mut delay_ms: Option<u64> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "code" => {
                            if code.is_some() {
                                return Err(de::Error::duplicate_field("code"));
                            }
                            code = Some(map.next_value()?);
                        }
                        "delayMs" | "delay_ms" | "ms" => {
                            if delay_ms.is_some() {
                                return Err(de::Error::duplicate_field("delayMs"));
                            }
                            delay_ms = Some(map.next_value()?);
                        }
                        _ => {
                            let _: de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let kind_str = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                match kind_str.trim().to_ascii_lowercase().as_str() {
                    "stream_reset" | "rst_stream" => Ok(FaultAction::StreamReset),
                    "protocol_error" => Ok(FaultAction::ProtocolError),
                    "connection_refused" => Ok(FaultAction::ConnectionRefused),
                    "status_code" => {
                        let raw_code = code.ok_or_else(|| de::Error::missing_field("code"))?;
                        let code_str = raw_code.into_string().map_err(de::Error::custom)?;
                        Ok(FaultAction::StatusCode { code: code_str })
                    }
                    "delay_ms" => {
                        let ms = delay_ms.ok_or_else(|| de::Error::missing_field("delayMs"))?;
                        Ok(FaultAction::DelayMs { delay_ms: ms })
                    }
                    other => Err(de::Error::custom(format!(
                        "unsupported fault action kind '{other}'"
                    ))),
                }
            }
        }

        deserializer.deserialize_any(FaultActionVisitor)
    }
}

/// Deterministic fault injection rule matching outbound network/RPC operations.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultRule {
    pub boundary: FaultBoundary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_or_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth_call: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    pub action: FaultAction,
}

impl FaultRule {
    /// Validate rule invariants (e.g. 1-based `nthCall`, non-empty `status_code`).
    pub fn validate(&self) -> Result<()> {
        if self.nth_call == Some(0) {
            bail!("fault rule nthCall must be >= 1 (1-based)");
        }
        self.action.validate()?;
        Ok(())
    }

    /// Format this rule in inline CLI syntax, e.g.
    /// `http:api.example.com:/v1/orders:1=stream_reset`.
    pub fn to_inline_string(&self) -> String {
        let mut out = String::from(self.boundary.as_str());
        if self.nth_call.is_some() {
            out.push(':');
            out.push_str(self.authority.as_deref().unwrap_or(""));
            out.push(':');
            out.push_str(self.path_or_method.as_deref().unwrap_or(""));
            out.push(':');
            out.push_str(&self.nth_call.unwrap().to_string());
        } else if let Some(path) = self.path_or_method.as_deref() {
            out.push(':');
            out.push_str(self.authority.as_deref().unwrap_or(""));
            out.push(':');
            out.push_str(path);
        } else if let Some(auth) = self.authority.as_deref() {
            out.push(':');
            out.push_str(auth);
        }

        if let Some(seed) = self.seed {
            out.push_str(&format!("@seed={seed}"));
        }
        out.push('=');
        out.push_str(&self.action.to_inline_string());
        out
    }

    /// Returns `true` iff this rule matches the observed call parameters.
    pub fn matches(
        &self,
        boundary: FaultBoundary,
        authority: Option<&str>,
        path_or_method: Option<&str>,
        call_index_1_based: u32,
        seed: u64,
    ) -> bool {
        if self.boundary != FaultBoundary::Any && self.boundary != boundary {
            return false;
        }
        if let Some(expected_seed) = self.seed {
            if seed != expected_seed {
                return false;
            }
        }
        if let Some(expected_nth) = self.nth_call {
            if call_index_1_based != expected_nth {
                return false;
            }
        }
        if !match_pattern(self.authority.as_deref(), authority, true) {
            return false;
        }
        if !match_pattern(self.path_or_method.as_deref(), path_or_method, false) {
            return false;
        }
        true
    }
}

fn match_pattern(pattern: Option<&str>, haystack: Option<&str>, case_insensitive: bool) -> bool {
    let Some(pat) = pattern else {
        return true;
    };
    if pat.is_empty() || pat == "*" {
        return true;
    }
    let Some(hay) = haystack else {
        return false;
    };
    if pat.contains('*') || pat.contains('?') {
        if case_insensitive {
            glob_match(&pat.to_ascii_lowercase(), &hay.to_ascii_lowercase())
        } else {
            glob_match(pat, hay)
        }
    } else if case_insensitive {
        hay.to_ascii_lowercase().contains(&pat.to_ascii_lowercase())
    } else {
        hay.contains(pat)
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Versioned fault specification document (`rewind-fault-spec/v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultSpecV1 {
    #[serde(default = "default_fault_spec_schema_version")]
    pub schema_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub rules: Vec<FaultRule>,
}

impl Default for FaultSpecV1 {
    fn default() -> Self {
        Self {
            schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
            description: None,
            rules: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SingleRuleFaultSpecV1 {
    #[serde(default = "default_fault_spec_schema_version")]
    schema_version: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(flatten)]
    rule: FaultRule,
}

impl FaultSpecV1 {
    /// Parse a `FaultSpecV1` from JSON, supporting both `rules: [...]` and single-rule flat objects.
    pub fn from_json_str(raw: &str) -> Result<Self> {
        let val: serde_json::Value =
            serde_json::from_str(raw).context("failed to parse rewind-fault-spec/v1 JSON")?;
        let spec: FaultSpecV1 = match val.as_object() {
            Some(obj) if obj.contains_key("boundary") && !obj.contains_key("rules") => {
                let single: SingleRuleFaultSpecV1 = serde_json::from_value(val)
                    .context("failed to parse single-rule rewind-fault-spec/v1 JSON")?;
                FaultSpecV1 {
                    schema_version: single.schema_version,
                    description: single.description,
                    rules: vec![single.rule],
                }
            }
            _ => serde_json::from_value(val)
                .context("failed to parse rewind-fault-spec/v1 JSON")?,
        };

        spec.validate()?;
        Ok(spec)
    }

    /// Validate schema version and all contained rules.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != FAULT_SPEC_SCHEMA_VERSION {
            bail!(
                "unsupported fault spec schemaVersion '{}', expected '{}'",
                self.schema_version,
                FAULT_SPEC_SCHEMA_VERSION
            );
        }
        for (idx, rule) in self.rules.iter().enumerate() {
            rule.validate()
                .with_context(|| format!("invalid fault rule at index {idx}"))?;
        }
        Ok(())
    }

    /// Read and validate a `FaultSpecV1` JSON file from disk.
    pub fn read_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read fault spec file {}", path.display()))?;
        Self::from_json_str(&raw)
            .with_context(|| format!("invalid fault spec file {}", path.display()))
    }

    /// Validate and write this `FaultSpecV1` as pretty JSON to disk.
    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create directory for {}", path.display())
                })?;
            }
        }
        let mut json = serde_json::to_string_pretty(self)
            .context("failed to serialize FaultSpecV1 to JSON")?;
        json.push('\n');
        fs::write(path, json)
            .with_context(|| format!("failed to write fault spec file {}", path.display()))?;
        Ok(())
    }
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn is_valid_port(s: &str) -> bool {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    matches!(s.parse::<u16>(), Ok(p) if p >= 1)
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn parse_nth_call_segment(s: &str) -> Result<Option<u32>> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let n = t
        .parse::<u32>()
        .with_context(|| format!("invalid nthCall '{t}' in fault rule"))?;
    if n == 0 {
        bail!("fault rule nthCall must be >= 1 (1-based)");
    }
    Ok(Some(n))
}

/// Split by `:` outside `[...]` brackets so IPv6 literals like `[::1]:8080` stay intact.
fn split_colon_bracket_aware(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Parse an inline fault rule of the form:
/// `<boundary>[:<authority>[:<pathOrMethod>[:<nthCall>]]][@seed=<S>]=<action>`.
pub fn parse_inline_fault_rule(raw: &str) -> Result<FaultRule> {
    let trimmed = raw.trim();
    let (lhs, action_str) = trimmed
        .rsplit_once('=')
        .ok_or_else(|| anyhow::anyhow!("fault rule '{trimmed}' must contain '=<action>'"))?;

    let action = FaultAction::parse_str(action_str)?;

    let (target_str, seed) = if let Some((before_seed, seed_str)) = lhs.rsplit_once("@seed=") {
        let parsed_seed = seed_str
            .trim()
            .parse::<u64>()
            .with_context(|| format!("invalid @seed value '{seed_str}' in fault rule"))?;
        (before_seed.trim(), Some(parsed_seed))
    } else {
        (lhs.trim(), None)
    };

    if target_str.is_empty() {
        bail!("fault rule '{trimmed}' is missing a boundary");
    }

    let (boundary_str, rest_opt) = match target_str.split_once(':') {
        Some((b, r)) => (b, Some(r)),
        None => (target_str, None),
    };
    let boundary = FaultBoundary::from_str_name(boundary_str)
        .ok_or_else(|| anyhow::anyhow!("unsupported fault boundary '{boundary_str}'"))?;

    let (authority, path_or_method, nth_call) = match rest_opt {
        None | Some("") => (None, None, None),
        Some(rest) => {
            let segs = split_colon_bracket_aware(rest);
            match segs.as_slice() {
                [s0] => (non_empty_trimmed(s0), None, None),
                [s0, s1] => {
                    if !s0.trim().is_empty() && is_valid_port(s1.trim()) {
                        (
                            Some(format!("{}:{}", s0.trim(), s1.trim())),
                            None,
                            None,
                        )
                    } else {
                        (non_empty_trimmed(s0), non_empty_trimmed(s1), None)
                    }
                }
                [s0, s1, s2] => {
                    if !s0.trim().is_empty() && is_valid_port(s1.trim()) {
                        let auth = Some(format!("{}:{}", s0.trim(), s1.trim()));
                        if is_ascii_digits(s2.trim()) {
                            (auth, None, parse_nth_call_segment(s2)?)
                        } else {
                            (auth, non_empty_trimmed(s2), None)
                        }
                    } else {
                        (
                            non_empty_trimmed(s0),
                            non_empty_trimmed(s1),
                            parse_nth_call_segment(s2)?,
                        )
                    }
                }
                [s0, s1, s2, s3] => {
                    if !s0.trim().is_empty() && is_valid_port(s1.trim()) {
                        (
                            Some(format!("{}:{}", s0.trim(), s1.trim())),
                            non_empty_trimmed(s2),
                            parse_nth_call_segment(s3)?,
                        )
                    } else {
                        bail!("too many ':' segments in fault rule target '{target_str}'");
                    }
                }
                _ => bail!("too many ':' segments in fault rule target '{target_str}'"),
            }
        }
    };

    let rule = FaultRule {
        boundary,
        authority,
        path_or_method,
        nth_call,
        seed,
        action,
    };
    rule.validate()?;
    Ok(rule)
}

/// Parse a CLI `--fault-spec` argument: inline JSON (`{...}`), existing JSON file path,
/// missing `.json` path (error), or inline rule shorthand.
pub fn parse_fault_spec_arg(path_or_inline: &str) -> Result<Vec<FaultRule>> {
    let trimmed = path_or_inline.trim();
    if trimmed.is_empty() {
        bail!("fault spec argument must not be empty");
    }
    if trimmed.starts_with('{') {
        let spec = FaultSpecV1::from_json_str(trimmed)?;
        return Ok(spec.rules);
    }
    let path = Path::new(trimmed);
    if path.is_file() {
        let spec = FaultSpecV1::read_from_file(path)?;
        return Ok(spec.rules);
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        bail!("fault spec file not found: {}", path.display());
    }
    Ok(vec![parse_inline_fault_rule(trimmed)?])
}

/// Parse multiple `--fault-spec` CLI arguments into a flat list of validated `FaultRule`s.
pub fn parse_fault_spec_args(args: &[String]) -> Result<Vec<FaultRule>> {
    let mut rules = Vec::new();
    for arg in args {
        rules.extend(parse_fault_spec_arg(arg)?);
    }
    Ok(rules)
}

#[derive(Clone, Debug, Default)]
struct ExtractedTarget {
    authority: Option<String>,
    path_or_method: Option<String>,
    has_http_hint: bool,
    has_grpc_hint: bool,
}

const SOURCE_FILE_EXTENSIONS: &[&str] = &[
    "java", "kt", "kts", "scala", "groovy", "py", "rs", "js", "jsx", "ts", "tsx", "go", "c",
    "cc", "cpp", "h", "hpp", "cs", "rb", "php", "swift",
];

fn trim_trailing_punct(s: &str) -> &str {
    s.trim_end_matches(|c: char| matches!(c, ')' | ']' | '}' | ',' | ';' | '\'' | '"' | '.'))
}

fn extract_url_target(line: &str) -> Option<(String, Option<String>)> {
    for scheme in ["https://", "http://"] {
        if let Some(pos) = line.find(scheme) {
            let rest = &line[pos + scheme.len()..];
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
                .unwrap_or(rest.len());
            let url_body = trim_trailing_punct(&rest[..end]);
            if url_body.is_empty() {
                continue;
            }
            let (auth_raw, path_raw) = match url_body.find('/') {
                Some(slash) => (&url_body[..slash], Some(&url_body[slash..])),
                None => (url_body, None),
            };
            let auth = auth_raw.trim();
            if auth.is_empty() {
                continue;
            }
            let path = path_raw.and_then(|p| {
                let clean = p.split(['?', '#']).next().unwrap_or("");
                if clean.is_empty() {
                    None
                } else {
                    Some(clean.to_string())
                }
            });
            return Some((auth.to_string(), path));
        }
    }
    None
}

fn is_host_candidate(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if host.starts_with('[') && host.ends_with(']') {
        return true;
    }
    // IPv4 check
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
            let tld_lower = tld.to_ascii_lowercase();
            if SOURCE_FILE_EXTENSIONS.contains(&tld_lower.as_str()) {
                return false;
            }
            return true;
        }
    }
    false
}

fn extract_host_port_target(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b':' {
            continue;
        }
        // Check port digits right after ':'
        let after = &line[idx + 1..];
        let port_len = after
            .bytes()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if port_len == 0 {
            continue;
        }
        let port_str = &after[..port_len];
        if !is_valid_port(port_str) {
            continue;
        }
        // Ensure port doesn't immediately precede another identifier char like ':' (e.g. IPv6 middle)
        if let Some(next_ch) = after[port_len..].chars().next() {
            if next_ch.is_ascii_alphanumeric() || next_ch == ':' {
                continue;
            }
        }
        // Walk backwards for host
        let before = &line[..idx];
        let host_start = before
            .rfind(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'))
            })
            .map(|i| i + 1)
            .unwrap_or(0);
        let host = &before[host_start..];
        if !host.is_empty() && is_host_candidate(host) {
            return Some(format!("{host}:{port_str}"));
        }
    }
    None
}

fn is_grpc_ident(s: &str, allow_dots: bool) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    s.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == '_' || (allow_dots && c == '.')
    })
}

fn extract_grpc_method(line: &str) -> Option<String> {
    for raw_tok in line.split_whitespace() {
        let tok = trim_trailing_punct(raw_tok).trim_start_matches(|c: char| {
            matches!(c, '(' | '[' | '{' | '\'' | '"')
        });
        if tok.starts_with("http://") || tok.starts_with("https://") {
            continue;
        }
        let (leading_slash, body) = match tok.strip_prefix('/') {
            Some(b) => (true, b),
            None => (false, tok),
        };
        if let Some((svc, method)) = body.split_once('/') {
            if svc.contains('.')
                && is_grpc_ident(svc, true)
                && is_grpc_ident(method, false)
            {
                return Some(if leading_slash {
                    format!("/{svc}/{method}")
                } else {
                    format!("{svc}/{method}")
                });
            }
        }
    }
    None
}

fn extract_target_from_line(line: &str) -> ExtractedTarget {
    let lower = line.to_ascii_lowercase();
    let has_http_hint = lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("http/")
        || lower.contains("httpclient")
        || lower.contains("httptimeoutexception")
        || lower.contains("http2");
    let has_grpc_hint = lower.contains("grpc")
        || lower.contains("statusruntimeexception")
        || lower.contains("statusexception");

    let mut authority = None;
    let mut path_or_method = None;

    if let Some((auth, path)) = extract_url_target(line) {
        authority = Some(auth);
        path_or_method = path;
    } else if let Some(host_port) = extract_host_port_target(line) {
        authority = Some(host_port);
    }

    if path_or_method.is_none() {
        if let Some(grpc_method) = extract_grpc_method(line) {
            path_or_method = Some(grpc_method);
        }
    }

    ExtractedTarget {
        authority,
        path_or_method,
        has_http_hint,
        has_grpc_hint,
    }
}

fn extract_grpc_status_code(line: &str) -> Option<String> {
    const GRPC_CODES: &[&str] = &[
        "CANCELLED",
        "UNKNOWN",
        "INVALID_ARGUMENT",
        "DEADLINE_EXCEEDED",
        "NOT_FOUND",
        "ALREADY_EXISTS",
        "PERMISSION_DENIED",
        "RESOURCE_EXHAUSTED",
        "FAILED_PRECONDITION",
        "ABORTED",
        "OUT_OF_RANGE",
        "UNIMPLEMENTED",
        "INTERNAL",
        "UNAVAILABLE",
        "DATA_LOSS",
        "UNAUTHENTICATED",
    ];

    let lower = line.to_ascii_lowercase();
    let has_grpc_marker = lower.contains("statusruntimeexception")
        || lower.contains("statusexception")
        || lower.contains("status.code.")
        || lower.contains("status$code.")
        || lower.contains("grpc");
    if !has_grpc_marker {
        return None;
    }

    for marker in ["Status.Code.", "Status$Code."] {
        if let Some(pos) = line.find(marker) {
            let rest = &line[pos + marker.len()..];
            let code: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !code.is_empty() {
                return Some(code.to_ascii_uppercase());
            }
        }
    }

    let upper = line.to_ascii_uppercase();
    for code in GRPC_CODES {
        if let Some(pos) = upper.find(code) {
            let prev_ok = pos == 0
                || !upper.as_bytes()[pos - 1].is_ascii_alphanumeric()
                    && upper.as_bytes()[pos - 1] != b'_';
            let after_idx = pos + code.len();
            let next_ok = after_idx == upper.len()
                || !upper.as_bytes()[after_idx].is_ascii_alphanumeric()
                    && upper.as_bytes()[after_idx] != b'_';
            if prev_ok && next_ok {
                return Some((*code).to_string());
            }
        }
    }

    None
}

fn parse_3digit_http_code(s: &str) -> Option<String> {
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() == 3 {
        if let Ok(code) = digits.parse::<u16>() {
            if (400..=599).contains(&code) {
                return Some(digits);
            }
        }
    }
    None
}

fn extract_http_status_code(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();

    for prefix in [
        "http/2 ",
        "http/1.1 ",
        "http/1.0 ",
        "http ",
        "status code:",
        "status code ",
        "status_code:",
        "status_code=",
        "statuscode=",
        "statuscode:",
        "status=",
        "status:",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(prefix) {
            let start = search_from + rel + prefix.len();
            let boundary_ok = search_from + rel == 0
                || !lower.as_bytes()[search_from + rel - 1].is_ascii_alphanumeric();
            if boundary_ok {
                if let Some(code) = parse_3digit_http_code(&line[start..]) {
                    return Some(code);
                }
            }
            search_from = start;
        }
    }

    for (phrase, code) in [
        ("503 service unavailable", "503"),
        ("502 bad gateway", "502"),
        ("504 gateway timeout", "504"),
        ("500 internal server error", "500"),
        ("429 too many requests", "429"),
    ] {
        if lower.contains(phrase) {
            return Some(code.to_string());
        }
    }

    None
}

fn extract_delay_ms(line: &str) -> u64 {
    let lower = line.to_ascii_lowercase();
    for (unit, mult) in [("ms", 1u64), ("seconds", 1_000), ("second", 1_000), ("sec", 1_000), ("s", 1_000)] {
        let mut idx = 0usize;
        while let Some(pos) = lower[idx..].find(unit) {
            let abs = idx + pos;
            let after_idx = abs + unit.len();
            let after_ok = after_idx == lower.len()
                || !lower.as_bytes()[after_idx].is_ascii_alphabetic();
            if after_ok {
                let before = lower[..abs].trim_end();
                let digits_start = before
                    .rfind(|c: char| !c.is_ascii_digit())
                    .map(|i| i + 1)
                    .unwrap_or(0);
                let num_str = &before[digits_start..];
                if !num_str.is_empty() {
                    let prev_ok = digits_start == 0
                        || !before.as_bytes()[digits_start - 1].is_ascii_alphabetic();
                    if prev_ok {
                        if let Ok(n) = num_str.parse::<u64>() {
                            if n > 0 {
                                return n.saturating_mul(mult);
                            }
                        }
                    }
                }
            }
            idx = abs + unit.len();
        }
    }
    DEFAULT_EXTRACTED_DELAY_MS
}

fn contains_word_phrase(haystack_lower: &str, phrase: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(phrase) {
        let abs = start + rel;
        let before_ok = abs == 0
            || !haystack_lower.as_bytes()[abs - 1].is_ascii_alphanumeric()
                && haystack_lower.as_bytes()[abs - 1] != b'_';
        let after = abs + phrase.len();
        let after_ok = after == haystack_lower.len()
            || !haystack_lower.as_bytes()[after].is_ascii_alphanumeric()
                && haystack_lower.as_bytes()[after] != b'_';
        if before_ok && after_ok {
            return true;
        }
        start = abs + phrase.len();
    }
    false
}

fn detect_action_and_boundary(
    line: &str,
    target: &ExtractedTarget,
) -> Option<(FaultBoundary, FaultAction)> {
    let lower = line.to_ascii_lowercase();

    if lower.contains("rst_stream")
        || lower.contains("streamresetexception")
        || contains_word_phrase(&lower, "stream reset")
    {
        return Some((FaultBoundary::Http, FaultAction::StreamReset));
    }

    if lower.contains("http2protocolexception")
        || lower.contains("protocol_error")
        || (lower.contains("http/2") && lower.contains("protocol error"))
    {
        return Some((FaultBoundary::Http, FaultAction::ProtocolError));
    }

    if let Some(code) = extract_grpc_status_code(line) {
        return Some((FaultBoundary::Grpc, FaultAction::StatusCode { code }));
    }

    if let Some(code) = extract_http_status_code(line) {
        return Some((FaultBoundary::Http, FaultAction::StatusCode { code }));
    }

    if lower.contains("connectexception")
        || lower.contains("connection refused")
        || lower.contains("econnrefused")
    {
        let boundary = if target.has_http_hint {
            FaultBoundary::Http
        } else if target.has_grpc_hint {
            FaultBoundary::Grpc
        } else {
            FaultBoundary::Socket
        };
        return Some((boundary, FaultAction::ConnectionRefused));
    }

    if lower.contains("httptimeoutexception") {
        return Some((
            FaultBoundary::Http,
            FaultAction::DelayMs {
                delay_ms: extract_delay_ms(line),
            },
        ));
    }

    if lower.contains("sockettimeoutexception") || lower.contains("read timed out") {
        let boundary = if target.has_http_hint {
            FaultBoundary::Http
        } else if target.has_grpc_hint {
            FaultBoundary::Grpc
        } else {
            FaultBoundary::Socket
        };
        return Some((
            boundary,
            FaultAction::DelayMs {
                delay_ms: extract_delay_ms(line),
            },
        ));
    }

    None
}

fn merge_context_target(
    line_target: &ExtractedTarget,
    ctx_target: &ExtractedTarget,
) -> ExtractedTarget {
    if line_target.authority.is_some() || line_target.path_or_method.is_some() {
        return line_target.clone();
    }
    ExtractedTarget {
        authority: ctx_target.authority.clone(),
        path_or_method: ctx_target.path_or_method.clone(),
        has_http_hint: line_target.has_http_hint || ctx_target.has_http_hint,
        has_grpc_hint: line_target.has_grpc_hint || ctx_target.has_grpc_hint,
    }
}

/// Extract deduplicated `FaultRule`s deterministically from a raw stack trace or log output.
pub fn extract_fault_rules_from_trace(trace: &str) -> Vec<FaultRule> {
    let mut rules = Vec::new();
    let mut seen = HashSet::new();
    let mut block_ctx = ExtractedTarget::default();

    for raw_line in trace.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            block_ctx = ExtractedTarget::default();
            continue;
        }

        let line_target = extract_target_from_line(line);
        let effective_target = merge_context_target(&line_target, &block_ctx);

        if let Some((boundary, action)) = detect_action_and_boundary(line, &effective_target) {
            let rule = FaultRule {
                boundary,
                authority: effective_target.authority.clone(),
                path_or_method: effective_target.path_or_method.clone(),
                nth_call: None,
                seed: None,
                action,
            };
            if seen.insert(rule.clone()) {
                rules.push(rule);
            }
        }

        if line_target.authority.is_some()
            || line_target.path_or_method.is_some()
            || line_target.has_http_hint
            || line_target.has_grpc_hint
        {
            if line_target.authority.is_some() {
                block_ctx.authority = line_target.authority;
                block_ctx.path_or_method = line_target.path_or_method;
            } else if line_target.path_or_method.is_some() {
                block_ctx.path_or_method = line_target.path_or_method;
            }
            block_ctx.has_http_hint = block_ctx.has_http_hint || line_target.has_http_hint;
            block_ctx.has_grpc_hint = block_ctx.has_grpc_hint || line_target.has_grpc_hint;
        }
    }

    rules
}

fn push_unique_rules(dest: &mut Vec<FaultRule>, seen: &mut HashSet<FaultRule>, src: Vec<FaultRule>) {
    for rule in src {
        if seen.insert(rule.clone()) {
            dest.push(rule);
        }
    }
}

fn format_exception_chain(chain: &[crate::capsule::CapsuleExceptionEntry]) -> String {
    let mut out = String::new();
    for entry in chain {
        match (entry.r#type.as_deref(), entry.message.as_deref()) {
            (Some(t), Some(m)) => out.push_str(&format!("{t}: {m}\n")),
            (Some(t), None) => out.push_str(&format!("{t}\n")),
            (None, Some(m)) => out.push_str(&format!("{m}\n")),
            (None, None) => {}
        }
    }
    out
}

/// Extract deduplicated `FaultRule`s deterministically from a `CapsuleV1` failure capsule.
pub fn extract_fault_rules_from_capsule(capsule: &CapsuleV1) -> Vec<FaultRule> {
    let mut rules = Vec::new();
    let mut seen = HashSet::new();

    for failure in &capsule.failures {
        let mut text = String::new();
        if let Some(summary) = &failure.summary {
            text.push_str(summary);
            text.push('\n');
        }
        text.push_str(&format_exception_chain(&failure.exception_chain));
        push_unique_rules(&mut rules, &mut seen, extract_fault_rules_from_trace(&text));
    }

    for run in &capsule.test_runs {
        if run.outcome.eq_ignore_ascii_case("passed")
            || run.outcome.eq_ignore_ascii_case("skipped")
        {
            continue;
        }
        let mut text = String::new();
        if let Some(msg) = &run.failure_message {
            text.push_str(msg);
            text.push('\n');
        }
        text.push_str(&format_exception_chain(&run.exception_chain));
        for frame in &run.failure_stack {
            text.push_str(frame);
            text.push('\n');
        }
        push_unique_rules(&mut rules, &mut seen, extract_fault_rules_from_trace(&text));
    }

    for task in &capsule.tasks {
        let mut text = String::new();
        if let Some(summary) = &task.failure_summary {
            text.push_str(summary);
            text.push('\n');
        }
        text.push_str(&format_exception_chain(&task.exception_chain));
        push_unique_rules(&mut rules, &mut seen, extract_fault_rules_from_trace(&text));
    }

    rules
}

/// Build a `FaultSpecV1` from an optional raw trace and/or `CapsuleV1`.
pub fn build_fault_spec_from_inputs(trace: Option<&str>, capsule: Option<&CapsuleV1>) -> FaultSpecV1 {
    let mut rules = Vec::new();
    let mut seen = HashSet::new();

    if let Some(raw_trace) = trace {
        push_unique_rules(
            &mut rules,
            &mut seen,
            extract_fault_rules_from_trace(raw_trace),
        );
    }
    if let Some(cap) = capsule {
        push_unique_rules(
            &mut rules,
            &mut seen,
            extract_fault_rules_from_capsule(cap),
        );
    }

    FaultSpecV1 {
        schema_version: FAULT_SPEC_SCHEMA_VERSION.to_string(),
        description: None,
        rules,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capsule::{
        CapsuleExceptionEntry, CapsuleFailure, CapsuleHostInfo, CapsuleTaskRecord, CapsuleTestRun,
        CAPSULE_SCHEMA_VERSION,
    };
    use tempfile::tempdir;

    #[test]
    fn fault_action_json_canonical_serialization_and_flexible_deserialization() {
        let cases = vec![
            (FaultAction::StreamReset, r#"{"kind":"stream_reset"}"#),
            (FaultAction::ProtocolError, r#"{"kind":"protocol_error"}"#),
            (
                FaultAction::StatusCode {
                    code: "503".to_string(),
                },
                r#"{"kind":"status_code","code":"503"}"#,
            ),
            (
                FaultAction::DelayMs { delay_ms: 250 },
                r#"{"kind":"delay_ms","delayMs":250}"#,
            ),
            (
                FaultAction::ConnectionRefused,
                r#"{"kind":"connection_refused"}"#,
            ),
        ];

        for (action, expected_json) in cases {
            let encoded = serde_json::to_string(&action).unwrap();
            assert_eq!(encoded, expected_json);
            let decoded: FaultAction = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, action);
        }

        // String shorthands and alternative JSON encodings
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""stream_reset""#).unwrap(),
            FaultAction::StreamReset
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""rst_stream""#).unwrap(),
            FaultAction::StreamReset
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""protocol_error""#).unwrap(),
            FaultAction::ProtocolError
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""connection_refused""#).unwrap(),
            FaultAction::ConnectionRefused
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""status_code:503""#).unwrap(),
            FaultAction::StatusCode {
                code: "503".to_string()
            }
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""status_code:UNAVAILABLE""#).unwrap(),
            FaultAction::StatusCode {
                code: "UNAVAILABLE".to_string()
            }
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#""delay_ms:250""#).unwrap(),
            FaultAction::DelayMs { delay_ms: 250 }
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#"{"kind":"status_code","code":503}"#).unwrap(),
            FaultAction::StatusCode {
                code: "503".to_string()
            }
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#"{"kind":"delay_ms","delay_ms":250}"#).unwrap(),
            FaultAction::DelayMs { delay_ms: 250 }
        );
        assert_eq!(
            serde_json::from_str::<FaultAction>(r#"{"kind":"delay_ms","ms":250}"#).unwrap(),
            FaultAction::DelayMs { delay_ms: 250 }
        );
    }

    #[test]
    fn inline_fault_rule_parsing_and_formatting_roundtrip() {
        let rule1 = parse_inline_fault_rule("http:api.example.com:/v1/orders:1=stream_reset").unwrap();
        assert_eq!(rule1.boundary, FaultBoundary::Http);
        assert_eq!(rule1.authority.as_deref(), Some("api.example.com"));
        assert_eq!(rule1.path_or_method.as_deref(), Some("/v1/orders"));
        assert_eq!(rule1.nth_call, Some(1));
        assert_eq!(rule1.seed, None);
        assert_eq!(rule1.action, FaultAction::StreamReset);
        assert_eq!(
            rule1.to_inline_string(),
            "http:api.example.com:/v1/orders:1=stream_reset"
        );

        let rule2 =
            parse_inline_fault_rule("http:localhost:8080:/v1/orders:1=stream_reset").unwrap();
        assert_eq!(rule2.authority.as_deref(), Some("localhost:8080"));
        assert_eq!(rule2.path_or_method.as_deref(), Some("/v1/orders"));
        assert_eq!(rule2.nth_call, Some(1));
        assert_eq!(
            rule2.to_inline_string(),
            "http:localhost:8080:/v1/orders:1=stream_reset"
        );

        let rule3 =
            parse_inline_fault_rule("socket:127.0.0.1:8080=connection_refused").unwrap();
        assert_eq!(rule3.boundary, FaultBoundary::Socket);
        assert_eq!(rule3.authority.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(rule3.path_or_method, None);
        assert_eq!(rule3.nth_call, None);
        assert_eq!(rule3.action, FaultAction::ConnectionRefused);
        assert_eq!(
            rule3.to_inline_string(),
            "socket:127.0.0.1:8080=connection_refused"
        );

        let rule4 =
            parse_inline_fault_rule("grpc:pkg.Service:Method:1=status_code:UNAVAILABLE").unwrap();
        assert_eq!(rule4.boundary, FaultBoundary::Grpc);
        assert_eq!(rule4.authority.as_deref(), Some("pkg.Service"));
        assert_eq!(rule4.path_or_method.as_deref(), Some("Method"));
        assert_eq!(rule4.nth_call, Some(1));
        assert_eq!(
            rule4.action,
            FaultAction::StatusCode {
                code: "UNAVAILABLE".to_string()
            }
        );
        assert_eq!(
            rule4.to_inline_string(),
            "grpc:pkg.Service:Method:1=status_code:UNAVAILABLE"
        );

        let rule5 = parse_inline_fault_rule("http@seed=42=delay_ms:250").unwrap();
        assert_eq!(rule5.boundary, FaultBoundary::Http);
        assert_eq!(rule5.authority, None);
        assert_eq!(rule5.path_or_method, None);
        assert_eq!(rule5.nth_call, None);
        assert_eq!(rule5.seed, Some(42));
        assert_eq!(rule5.action, FaultAction::DelayMs { delay_ms: 250 });
        assert_eq!(rule5.to_inline_string(), "http@seed=42=delay_ms:250");

        let rule6 = parse_inline_fault_rule("http::/v1/orders:2=protocol_error").unwrap();
        assert_eq!(rule6.authority, None);
        assert_eq!(rule6.path_or_method.as_deref(), Some("/v1/orders"));
        assert_eq!(rule6.nth_call, Some(2));
        assert_eq!(
            rule6.to_inline_string(),
            "http::/v1/orders:2=protocol_error"
        );

        // Reject 0-based nthCall
        assert!(parse_inline_fault_rule("http:api.example.com:/v1/orders:0=stream_reset").is_err());
    }

    #[test]
    fn fault_rule_matching_covers_boundary_seed_nth_glob_and_case_sensitivity() {
        let rule = FaultRule {
            boundary: FaultBoundary::Http,
            authority: Some("*.Example.COM".to_string()),
            path_or_method: Some("/v1/orders*".to_string()),
            nth_call: Some(2),
            seed: Some(7),
            action: FaultAction::StreamReset,
        };

        assert!(rule.matches(
            FaultBoundary::Http,
            Some("api.example.com"),
            Some("/v1/orders/123"),
            2,
            7
        ));
        // Wrong boundary
        assert!(!rule.matches(
            FaultBoundary::Grpc,
            Some("api.example.com"),
            Some("/v1/orders/123"),
            2,
            7
        ));
        // Wrong seed
        assert!(!rule.matches(
            FaultBoundary::Http,
            Some("api.example.com"),
            Some("/v1/orders/123"),
            2,
            8
        ));
        // Wrong nth_call
        assert!(!rule.matches(
            FaultBoundary::Http,
            Some("api.example.com"),
            Some("/v1/orders/123"),
            1,
            7
        ));
        // Case-sensitive path mismatch
        assert!(!rule.matches(
            FaultBoundary::Http,
            Some("api.example.com"),
            Some("/V1/orders/123"),
            2,
            7
        ));

        // Substring match and Any boundary
        let any_rule = FaultRule {
            boundary: FaultBoundary::Any,
            authority: Some("orders".to_string()),
            path_or_method: Some("Create".to_string()),
            nth_call: None,
            seed: None,
            action: FaultAction::ConnectionRefused,
        };
        assert!(any_rule.matches(
            FaultBoundary::Grpc,
            Some("ORDERS.internal:9090"),
            Some("/pkg.OrderService/CreateOrder"),
            99,
            123
        ));
        assert!(!any_rule.matches(
            FaultBoundary::Grpc,
            Some("ORDERS.internal:9090"),
            Some("/pkg.OrderService/createOrder"),
            99,
            123
        ));
    }

    #[test]
    fn fault_spec_v1_json_supports_rules_and_flat_single_rule_and_file_roundtrip() {
        let multi = r#"{
            "schemaVersion": "rewind-fault-spec/v1",
            "description": "repro net flake",
            "rules": [
                {
                    "boundary": "http",
                    "authority": "api.example.com",
                    "pathOrMethod": "/v1/orders",
                    "nthCall": 1,
                    "action": { "kind": "status_code", "code": 503 }
                }
            ]
        }"#;
        let spec = FaultSpecV1::from_json_str(multi).unwrap();
        assert_eq!(spec.schema_version, FAULT_SPEC_SCHEMA_VERSION);
        assert_eq!(spec.rules.len(), 1);
        assert_eq!(
            spec.rules[0].action,
            FaultAction::StatusCode {
                code: "503".to_string()
            }
        );

        let flat = r#"{
            "schemaVersion": "rewind-fault-spec/v1",
            "boundary": "grpc",
            "authority": "orders.internal:9090",
            "pathOrMethod": "/orders.Service/Create",
            "action": "status_code:UNAVAILABLE"
        }"#;
        let flat_spec = FaultSpecV1::from_json_str(flat).unwrap();
        assert_eq!(flat_spec.rules.len(), 1);
        assert_eq!(flat_spec.rules[0].boundary, FaultBoundary::Grpc);

        // Wrong schemaVersion rejected
        let bad_ver = r#"{"schemaVersion":"rewind-fault-spec/v99","rules":[]}"#;
        assert!(FaultSpecV1::from_json_str(bad_ver).is_err());

        // nthCall: 0 rejected
        let bad_nth = r#"{"schemaVersion":"rewind-fault-spec/v1","boundary":"http","nthCall":0,"action":"stream_reset"}"#;
        assert!(FaultSpecV1::from_json_str(bad_nth).is_err());

        // File roundtrip + parse_fault_spec_args
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("sub/fault.json");
        spec.write_to_file(&file_path).unwrap();
        let loaded = FaultSpecV1::read_from_file(&file_path).unwrap();
        assert_eq!(loaded, spec);

        let args = vec![
            file_path.to_string_lossy().into_owned(),
            flat.to_string(),
            "socket:127.0.0.1:8080=connection_refused".to_string(),
        ];
        let combined = parse_fault_spec_args(&args).unwrap();
        assert_eq!(combined.len(), 3);

        // Missing .json path -> error
        let missing = dir.path().join("does-not-exist.json");
        assert!(parse_fault_spec_arg(&missing.to_string_lossy()).is_err());
    }

    #[test]
    fn extract_fault_rules_from_trace_detects_all_patterns_and_deduplicates() {
        let trace = r#"
java.io.IOException: HTTP/2 RST_STREAM received from https://api.example.com:8443/v1/orders
java.io.IOException: HTTP/2 RST_STREAM received from https://api.example.com:8443/v1/orders
jdk.internal.net.http.common.Http2ProtocolException: PROTOCOL_ERROR on https://edge.example.com/stream

io.grpc.StatusRuntimeException: UNAVAILABLE: upstream reset on /orders.OrderService/CreateOrder

Response failed: HTTP/1.1 503 Service Unavailable from https://billing.internal/charge
Client got status=429 from https://rate.internal/check

Requesting https://checkout.internal:9443/pay
Caused by: java.net.ConnectException: Connection refused

java.net.ConnectException: ECONNREFUSED 10.0.0.8:5432

java.net.SocketTimeoutException: Read timed out after 3500ms at 127.0.0.1:8080
    at com.example.Client.call(Client.java:123)
java.net.http.HttpTimeoutException: request timed out to https://slow.example.com/slow
"#;

        let rules = extract_fault_rules_from_trace(trace);
        assert_eq!(rules.len(), 9, "rules: {rules:#?}");

        assert_eq!(
            rules[0],
            FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("api.example.com:8443".to_string()),
                path_or_method: Some("/v1/orders".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::StreamReset,
            }
        );
        assert_eq!(
            rules[1],
            FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("edge.example.com".to_string()),
                path_or_method: Some("/stream".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::ProtocolError,
            }
        );
        assert_eq!(
            rules[2],
            FaultRule {
                boundary: FaultBoundary::Grpc,
                authority: None,
                path_or_method: Some("/orders.OrderService/CreateOrder".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::StatusCode {
                    code: "UNAVAILABLE".to_string()
                },
            }
        );
        assert_eq!(
            rules[3],
            FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("billing.internal".to_string()),
                path_or_method: Some("/charge".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::StatusCode {
                    code: "503".to_string()
                },
            }
        );
        assert_eq!(
            rules[4],
            FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("rate.internal".to_string()),
                path_or_method: Some("/check".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::StatusCode {
                    code: "429".to_string()
                },
            }
        );
        assert_eq!(
            rules[5],
            FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("checkout.internal:9443".to_string()),
                path_or_method: Some("/pay".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::ConnectionRefused,
            }
        );
        assert_eq!(
            rules[6],
            FaultRule {
                boundary: FaultBoundary::Socket,
                authority: Some("10.0.0.8:5432".to_string()),
                path_or_method: None,
                nth_call: None,
                seed: None,
                action: FaultAction::ConnectionRefused,
            }
        );
        assert_eq!(
            rules[7],
            FaultRule {
                boundary: FaultBoundary::Socket,
                authority: Some("127.0.0.1:8080".to_string()),
                path_or_method: None,
                nth_call: None,
                seed: None,
                action: FaultAction::DelayMs { delay_ms: 3500 },
            }
        );
        assert_eq!(
            rules[8],
            FaultRule {
                boundary: FaultBoundary::Http,
                authority: Some("slow.example.com".to_string()),
                path_or_method: Some("/slow".to_string()),
                nth_call: None,
                seed: None,
                action: FaultAction::DelayMs {
                    delay_ms: DEFAULT_EXTRACTED_DELAY_MS
                },
            }
        );
    }

    #[test]
    fn extract_fault_rules_from_capsule_and_build_spec() {
        let capsule = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-11T00:00:00Z".to_string(),
            profile_tier: None,
            requested_tasks: vec![],
            build_outcome: Some("FAILED".to_string()),
            host: CapsuleHostInfo {
                os: "linux".to_string(),
                ..Default::default()
            },
            git: None,
            tasks: vec![CapsuleTaskRecord {
                order: 1,
                task_path: ":test".to_string(),
                start_ms: 0,
                duration_ms: 10,
                outcome: "FAILED".to_string(),
                failure_summary: Some("HTTP/2 502 Bad Gateway at https://gw.local/api".to_string()),
                exception_chain: vec![],
            }],
            test_launches: vec![],
            test_runs: vec![CapsuleTestRun {
                order: 1,
                task_path: ":test".to_string(),
                class_name: Some("OrderClientTest".to_string()),
                method_name: "testRetry".to_string(),
                display_name: "testRetry()".to_string(),
                outcome: "FAILED".to_string(),
                start_ms: 0,
                duration_ms: 5,
                fork: None,
                failure_message: Some("io.grpc.StatusException: DEADLINE_EXCEEDED on pkg.OrderSvc/Get".to_string()),
                failure_stack: vec![],
                exception_chain: vec![],
            }],
            failures: vec![CapsuleFailure {
                kind: "test".to_string(),
                task_path: ":test".to_string(),
                class_name: Some("OrderClientTest".to_string()),
                method_name: Some("testRetry".to_string()),
                fork: None,
                summary: None,
                exception_chain: vec![CapsuleExceptionEntry {
                    r#type: Some("java.io.IOException".to_string()),
                    message: Some("StreamResetException: stream reset".to_string()),
                }],
            }],
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };

        let spec = build_fault_spec_from_inputs(
            Some("java.net.ConnectException: Connection refused 127.0.0.1:9000"),
            Some(&capsule),
        );
        assert_eq!(spec.schema_version, FAULT_SPEC_SCHEMA_VERSION);
        assert_eq!(spec.rules.len(), 4);
        assert_eq!(spec.rules[0].action, FaultAction::ConnectionRefused);
        assert_eq!(spec.rules[1].action, FaultAction::StreamReset);
        assert_eq!(
            spec.rules[2].action,
            FaultAction::StatusCode {
                code: "DEADLINE_EXCEEDED".to_string()
            }
        );
        assert_eq!(
            spec.rules[3].action,
            FaultAction::StatusCode {
                code: "502".to_string()
            }
        );
    }
}
