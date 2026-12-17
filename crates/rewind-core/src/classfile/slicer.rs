use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use super::parser::{
    descriptor_param_count, descriptor_param_slots, parse_descriptor_param_types, ACC_FINAL,
    ACC_STATIC, ClassView, CodeView, Instruction, MethodView, Operand,
};

// ---------------------------------------------------------------------------
// Public contract types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedStackFrame {
    pub class_name: String,
    pub internal_class_name: String,
    pub method_name: String,
    pub source_file: Option<String>,
    pub line_number: Option<u16>,
    pub is_lambda: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelpfulNpeHint {
    pub operation: String,
    pub field_or_method: Option<String>,
    pub receiver_expr: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedCrashTrace {
    pub exception_type: Option<String>,
    pub message: Option<String>,
    pub npe_hint: Option<HelpfulNpeHint>,
    pub assertion_actual: Option<String>,
    pub frames: Vec<ParsedStackFrame>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BreakpointRole {
    WindowOpenAfter,
    WindowCloseBefore,
    ConflictWrite,
}

impl BreakpointRole {
    /// Every role, in wire order. The agent's `RewindSurgicalStrategy.Role.parse` must accept
    /// each `as_upper_str` value (pinned by `SurgicalTargetSpecParseTest.RUST_ROLES`).
    pub const ALL: [BreakpointRole; 3] = [
        BreakpointRole::WindowOpenAfter,
        BreakpointRole::WindowCloseBefore,
        BreakpointRole::ConflictWrite,
    ];

    pub fn as_upper_str(self) -> &'static str {
        match self {
            BreakpointRole::WindowOpenAfter => "WINDOW_OPEN_AFTER",
            BreakpointRole::WindowCloseBefore => "WINDOW_CLOSE_BEFORE",
            BreakpointRole::ConflictWrite => "CONFLICT_WRITE",
        }
    }

    /// Same spellings the agent accepts: upper/lower case, `-` or `_`, or role code 0/1/2.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().replace('-', "_").as_str() {
            "WINDOW_OPEN_AFTER" | "0" => Some(BreakpointRole::WindowOpenAfter),
            "WINDOW_CLOSE_BEFORE" | "1" => Some(BreakpointRole::WindowCloseBefore),
            "CONFLICT_WRITE" | "2" => Some(BreakpointRole::ConflictWrite),
            _ => None,
        }
    }
}

impl SurgicalBreakpoint {
    /// JVM internal class name (`a/b/C`), as the agent normalizes it.
    fn internal_class_name(&self) -> String {
        self.class_name
            .trim()
            .replace('.', "/")
            .trim_start_matches('/')
            .to_string()
    }

    /// `a/b/C#method#desc@bci:ROLE`: identical to the agent's `TargetBci.key`, which is the
    /// site key the transformer emits at surgical points and the scheduler matches conflict
    /// sites against.
    pub fn site_key(&self) -> String {
        format!(
            "{}#{}#{}@{}:{}",
            self.internal_class_name(),
            self.method_name.trim(),
            self.descriptor.trim(),
            self.bci,
            self.role.as_upper_str()
        )
    }
}

fn validated_breakpoint(
    token: &str,
    class_name: Option<String>,
    method_name: Option<String>,
    descriptor: Option<String>,
    bci: Option<u64>,
    role: Option<&str>,
    line: Option<u16>,
    field_ref: Option<String>,
) -> Result<SurgicalBreakpoint> {
    let nonblank = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let class_name = nonblank(class_name)
        .ok_or_else(|| anyhow::anyhow!("missing class name in breakpoint `{token}`"))?;
    let method_name = nonblank(method_name)
        .ok_or_else(|| anyhow::anyhow!("missing method name in breakpoint `{token}`"))?;
    let descriptor = nonblank(descriptor)
        .filter(|d| d.starts_with('('))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "missing or invalid method descriptor (e.g. `(I)V`) in breakpoint `{token}`"
            )
        })?;
    let bci = bci
        .and_then(|b| u32::try_from(b).ok())
        .ok_or_else(|| anyhow::anyhow!("missing or invalid bci in breakpoint `{token}`"))?;
    let raw_role = role.ok_or_else(|| anyhow::anyhow!("missing role in breakpoint `{token}`"))?;
    let role = BreakpointRole::parse(raw_role).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown role `{raw_role}` in breakpoint `{token}` (expected one of {})",
            BreakpointRole::ALL.map(BreakpointRole::as_upper_str).join(", ")
        )
    })?;
    Ok(SurgicalBreakpoint {
        class_name,
        method_name,
        descriptor,
        bci,
        role,
        line,
        field_ref,
    })
}

fn breakpoint_from_json(idx: usize, v: &serde_json::Value) -> Result<SurgicalBreakpoint> {
    let token = v.to_string();
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("breakpoint #{idx} is not a JSON object: `{token}`"))?;
    let get_str = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| obj.get(*k).and_then(|x| x.as_str()))
            .map(str::to_string)
    };
    let bci = match obj.get("bci") {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    let role_code;
    let role = match obj.get("role") {
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(serde_json::Value::Number(n)) => {
            role_code = n.to_string();
            Some(role_code.as_str())
        }
        _ => None,
    };
    validated_breakpoint(
        &token,
        get_str(&["className", "class", "owner"]),
        get_str(&["methodName", "method"]),
        get_str(&["descriptor", "desc", "methodDesc"]),
        bci,
        role,
        obj.get("line")
            .and_then(|x| x.as_u64())
            .and_then(|l| u16::try_from(l).ok()),
        get_str(&["fieldRef"]),
    )
    .with_context(|| format!("breakpoint #{idx}"))
}

/// Compact token `Class#method#desc@bci:ROLE` (canonical) or `Class#method:desc@bci:ROLE`.
fn breakpoint_from_compact(token: &str) -> Result<SurgicalBreakpoint> {
    let (before_role, role) = token
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("missing `:ROLE` in breakpoint `{token}`"))?;
    let (sig, bci) = before_role
        .rsplit_once('@')
        .ok_or_else(|| anyhow::anyhow!("missing `@bci` in breakpoint `{token}`"))?;
    let (class_name, rest) = sig
        .split_once('#')
        .ok_or_else(|| anyhow::anyhow!("missing `Class#method` in breakpoint `{token}`"))?;
    let (method, desc) = if let Some((m, d)) = rest.split_once('#') {
        (m, Some(d))
    } else if let Some(i) = rest.find(":(") {
        (&rest[..i], Some(&rest[i + 1..]))
    } else {
        (rest, None)
    };
    validated_breakpoint(
        token,
        Some(class_name.to_string()),
        Some(method.to_string()),
        desc.map(str::to_string),
        bci.trim().parse().ok(),
        Some(role),
        None,
        None,
    )
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurgicalBreakpoint {
    pub class_name: String,
    pub method_name: String,
    pub descriptor: String,
    pub bci: u32,
    pub role: BreakpointRole,
    pub line: Option<u16>,
    pub field_ref: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetBciSet {
    pub breakpoints: Vec<SurgicalBreakpoint>,
    pub causal_shared_reads: Vec<String>,
    pub causal_mutators: Vec<String>,
}

impl TargetBciSet {
    /// Breakpoints sorted and de-duplicated by their site key, so every input spelling of
    /// the same set yields the same conflict sites and wire form.
    fn canonical_breakpoints(&self) -> Vec<(String, &SurgicalBreakpoint)> {
        let mut keyed: Vec<(String, &SurgicalBreakpoint)> =
            self.breakpoints.iter().map(|bp| (bp.site_key(), bp)).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        keyed.dedup_by(|a, b| a.0 == b.0);
        keyed
    }

    /// Conflict sites in the agent's site-key format (`Class#method#desc@bci:ROLE`).
    pub fn to_conflict_sites(&self) -> Vec<String> {
        self.canonical_breakpoints()
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }

    /// Canonical single-line JSON array handed to the JVM (`-Drewind.targetBciSet=`): only
    /// the fields the agent's parser reads, internal class names, sorted, fixed key order.
    pub fn to_canonical_wire(&self) -> String {
        let js = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
        let items: Vec<String> = self
            .canonical_breakpoints()
            .into_iter()
            .map(|(_, bp)| {
                format!(
                    "{{\"className\":{},\"methodName\":{},\"descriptor\":{},\"bci\":{},\"role\":\"{}\"}}",
                    js(bp.internal_class_name().as_str()),
                    js(bp.method_name.trim()),
                    js(bp.descriptor.trim()),
                    bp.bci,
                    bp.role.as_upper_str()
                )
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    /// Resolve a `--target-bci-set` value: a path to a `slice-crash --output-bci-set` file,
    /// an inline JSON object (`{"breakpoints":[...]}`), an inline JSON array of breakpoints,
    /// or a comma-separated compact list (`Class#method#desc@bci:ROLE`). Every breakpoint is
    /// validated (class, method, descriptor, bci, known role); an empty set is an error.
    pub fn from_path_or_json(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            anyhow::bail!("--target-bci-set is empty");
        }
        let path = Path::new(trimmed);
        let (content, origin) = if path.is_file() {
            let text = fs::read_to_string(path)
                .with_context(|| format!("failed to read target-bci-set file '{trimmed}'"))?;
            (text, format!("file '{trimmed}'"))
        } else if trimmed.starts_with('[') || trimmed.starts_with('{') {
            (trimmed.to_string(), "inline JSON".to_string())
        } else if !trimmed.contains('#') {
            anyhow::bail!(
                "--target-bci-set '{trimmed}' is neither a readable file nor a breakpoint spec (`Class#method#desc@bci:ROLE`)"
            );
        } else {
            (trimmed.to_string(), "compact list".to_string())
        };
        Self::parse_content(content.trim())
            .with_context(|| format!("invalid --target-bci-set ({origin})"))
    }

    fn parse_content(content: &str) -> Result<Self> {
        let mut set = TargetBciSet::default();
        if content.starts_with('{') || content.starts_with('[') {
            let value: serde_json::Value =
                serde_json::from_str(content).context("malformed JSON")?;
            let list = match &value {
                serde_json::Value::Array(list) => list,
                serde_json::Value::Object(obj) => {
                    let strings = |key: &str| -> Vec<String> {
                        obj.get(key)
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|s| s.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    set.causal_shared_reads = strings("causalSharedReads");
                    set.causal_mutators = strings("causalMutators");
                    obj.get("breakpoints")
                        .and_then(|b| b.as_array())
                        .ok_or_else(|| anyhow::anyhow!("JSON object has no \"breakpoints\" array"))?
                }
                _ => anyhow::bail!("expected a JSON object or array"),
            };
            for (idx, item) in list.iter().enumerate() {
                set.breakpoints.push(breakpoint_from_json(idx, item)?);
            }
        } else {
            for token in content.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                set.breakpoints.push(breakpoint_from_compact(token)?);
            }
        }
        if set.breakpoints.is_empty() {
            anyhow::bail!("contains no breakpoints; nothing to arm");
        }
        Ok(set)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedFrame {
    pub class_name: String,
    pub method_name: String,
    pub descriptor: String,
    pub line: Option<u16>,
    pub seed_bci: u32,
    pub disambiguated_by: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SliceResult {
    pub parsed_trace: ParsedCrashTrace,
    pub resolved_frames: Vec<ResolvedFrame>,
    pub target_bci_set: TargetBciSet,
    pub summary: String,
}

// ---------------------------------------------------------------------------
// Utility helpers
// ---------------------------------------------------------------------------

#[inline]
fn s<T: AsRef<str> + ?Sized>(val: &T) -> &str {
    val.as_ref()
}

// JVM opcodes used by CFG, def-use, and slicing.
const OP_NOP: u8 = 0x00;
const OP_ACONST_NULL: u8 = 0x01;
const OP_SIPUSH: u8 = 0x11;
const OP_LDC: u8 = 0x12;
const OP_LDC_W: u8 = 0x13;
const OP_LDC2_W: u8 = 0x14;
const OP_ILOAD: u8 = 0x15;
const OP_LLOAD: u8 = 0x16;
const OP_FLOAD: u8 = 0x17;
const OP_DLOAD: u8 = 0x18;
const OP_ALOAD: u8 = 0x19;
const OP_ILOAD_0: u8 = 0x1A;
const OP_ILOAD_3: u8 = 0x1D;
const OP_LLOAD_0: u8 = 0x1E;
const OP_LLOAD_3: u8 = 0x21;
const OP_FLOAD_0: u8 = 0x22;
const OP_FLOAD_3: u8 = 0x25;
const OP_DLOAD_0: u8 = 0x26;
const OP_DLOAD_3: u8 = 0x29;
const OP_ALOAD_0: u8 = 0x2A;
const OP_ALOAD_3: u8 = 0x2D;
const OP_IALOAD: u8 = 0x2E;
const OP_LALOAD: u8 = 0x2F;
const OP_DALOAD: u8 = 0x31;
const OP_SALOAD: u8 = 0x35;
const OP_ISTORE: u8 = 0x36;
const OP_LSTORE: u8 = 0x37;
const OP_FSTORE: u8 = 0x38;
const OP_DSTORE: u8 = 0x39;
const OP_ASTORE: u8 = 0x3A;
const OP_ISTORE_0: u8 = 0x3B;
const OP_ISTORE_3: u8 = 0x3E;
const OP_LSTORE_0: u8 = 0x3F;
const OP_LSTORE_3: u8 = 0x42;
const OP_FSTORE_0: u8 = 0x43;
const OP_FSTORE_3: u8 = 0x46;
const OP_DSTORE_0: u8 = 0x47;
const OP_DSTORE_3: u8 = 0x4A;
const OP_ASTORE_0: u8 = 0x4B;
const OP_ASTORE_3: u8 = 0x4E;
const OP_IASTORE: u8 = 0x4F;
const OP_SASTORE: u8 = 0x56;
const OP_POP: u8 = 0x57;
const OP_POP2: u8 = 0x58;
const OP_DUP: u8 = 0x59;
const OP_DUP_X1: u8 = 0x5A;
const OP_DUP_X2: u8 = 0x5B;
const OP_DUP2: u8 = 0x5C;
const OP_DUP2_X1: u8 = 0x5D;
const OP_DUP2_X2: u8 = 0x5E;
const OP_SWAP: u8 = 0x5F;
const OP_IADD: u8 = 0x60;
const OP_INEG: u8 = 0x74;
const OP_LNEG: u8 = 0x75;
const OP_DNEG: u8 = 0x77;
const OP_LXOR: u8 = 0x83;
const OP_IINC: u8 = 0x84;
const OP_I2L: u8 = 0x85;
const OP_I2D: u8 = 0x87;
const OP_L2D: u8 = 0x8A;
const OP_F2L: u8 = 0x8C;
const OP_F2D: u8 = 0x8D;
const OP_D2L: u8 = 0x8F;
const OP_I2S: u8 = 0x93;
const OP_LCMP: u8 = 0x94;
const OP_DCMPG: u8 = 0x98;
const OP_IFEQ: u8 = 0x99;
const OP_IFLE: u8 = 0x9E;
const OP_IF_ICMPEQ: u8 = 0x9F;
const OP_IF_ACMPNE: u8 = 0xA6;
const OP_GOTO: u8 = 0xA7;
const OP_JSR: u8 = 0xA8;
const OP_RET: u8 = 0xA9;
const OP_TABLESWITCH: u8 = 0xAA;
const OP_LOOKUPSWITCH: u8 = 0xAB;
const OP_IRETURN: u8 = 0xAC;
const OP_RETURN: u8 = 0xB1;
const OP_GETSTATIC: u8 = 0xB2;
const OP_PUTSTATIC: u8 = 0xB3;
const OP_GETFIELD: u8 = 0xB4;
const OP_PUTFIELD: u8 = 0xB5;
const OP_INVOKEVIRTUAL: u8 = 0xB6;
const OP_INVOKESPECIAL: u8 = 0xB7;
const OP_INVOKESTATIC: u8 = 0xB8;
const OP_INVOKEINTERFACE: u8 = 0xB9;
const OP_INVOKEDYNAMIC: u8 = 0xBA;
const OP_NEW: u8 = 0xBB;
const OP_NEWARRAY: u8 = 0xBC;
const OP_ANEWARRAY: u8 = 0xBD;
const OP_ARRAYLENGTH: u8 = 0xBE;
const OP_ATHROW: u8 = 0xBF;
const OP_CHECKCAST: u8 = 0xC0;
const OP_INSTANCEOF: u8 = 0xC1;
const OP_MONITORENTER: u8 = 0xC2;
const OP_MONITOREXIT: u8 = 0xC3;
const OP_MULTIANEWARRAY: u8 = 0xC5;
const OP_IFNULL: u8 = 0xC6;
const OP_IFNONNULL: u8 = 0xC7;
const OP_GOTO_W: u8 = 0xC8;
const OP_JSR_W: u8 = 0xC9;

fn is_cond_branch(op: u8) -> bool {
    (OP_IFEQ..=OP_IF_ACMPNE).contains(&op) || op == OP_IFNULL || op == OP_IFNONNULL
}

fn is_uncond_branch(op: u8) -> bool {
    op == OP_GOTO || op == OP_GOTO_W
}

fn is_switch(op: u8) -> bool {
    op == OP_TABLESWITCH || op == OP_LOOKUPSWITCH
}

fn is_return_or_throw(op: u8) -> bool {
    (OP_IRETURN..=OP_RETURN).contains(&op) || op == OP_ATHROW || op == OP_RET
}

fn is_invoke(op: u8) -> bool {
    (OP_INVOKEVIRTUAL..=OP_INVOKEDYNAMIC).contains(&op)
}

fn is_array_load(op: u8) -> bool {
    (OP_IALOAD..=OP_SALOAD).contains(&op)
}

fn is_array_store(op: u8) -> bool {
    (OP_IASTORE..=OP_SASTORE).contains(&op)
}

// ---------------------------------------------------------------------------
// 1. JVM stack trace parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct ExceptionBlock {
    exception_type: Option<String>,
    message: Option<String>,
    frame_start_idx: usize,
    frame_end_idx: usize,
    is_caused_by: bool,
    is_suppressed: bool,
}

fn parse_npe_hint(message: &str) -> Option<HelpfulNpeHint> {
    let extract_quoted = |text: &str, prefix: &str| -> Option<String> {
        let rest = text.strip_prefix(prefix)?;
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    };
    let extract_because = |text: &str| -> Option<String> {
        let idx = text.find("because \"")?;
        let rest = &text[idx + "because \"".len()..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    };

    if let Some(member) = extract_quoted(message, "Cannot invoke \"") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "invoke".to_string(),
            field_or_method: Some(member),
            receiver_expr: receiver,
        });
    }
    if let Some(field) = extract_quoted(message, "Cannot read field \"") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "read_field".to_string(),
            field_or_method: Some(field),
            receiver_expr: receiver,
        });
    }
    if let Some(field) = extract_quoted(message, "Cannot assign field \"") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "assign_field".to_string(),
            field_or_method: Some(field),
            receiver_expr: receiver,
        });
    }
    if message.starts_with("Cannot load from ") && message.contains(" array ") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "array_load".to_string(),
            field_or_method: None,
            receiver_expr: receiver,
        });
    }
    if message.starts_with("Cannot store to ") && message.contains(" array ") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "array_store".to_string(),
            field_or_method: None,
            receiver_expr: receiver,
        });
    }
    if message.starts_with("Cannot read the array length") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "array_length".to_string(),
            field_or_method: None,
            receiver_expr: receiver,
        });
    }
    if message.starts_with("Cannot enter synchronized block") {
        let receiver = extract_because(message);
        return Some(HelpfulNpeHint {
            operation: "monitorenter".to_string(),
            field_or_method: None,
            receiver_expr: receiver,
        });
    }
    None
}

fn parse_assertion_actual(message: &str) -> Option<String> {
    // JUnit 5: "expected: <foo> but was: <bar>"
    // JUnit 4: "expected:<foo> but was:<bar>"
    for needle in ["but was: <", "but was:<"] {
        if let Some(idx) = message.find(needle) {
            let rest = &message[idx + needle.len()..];
            if let Some(end) = rest.rfind('>') {
                return Some(rest[..end].trim().to_string());
            }
            return Some(rest.trim().to_string());
        }
    }
    // Generic "but was: bar"
    if let Some(idx) = message.find("but was:") {
        let rest = message[idx + "but was:".len()..].trim();
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    // AssertJ: "Expecting actual:\n  <bar>\nto be equal to:" or "Expecting actual: bar to ..."
    for needle in ["Expecting actual:", "Expecting:"] {
        if let Some(idx) = message.find(needle) {
            let rest = message[idx + needle.len()..].trim_start();
            let line = rest.lines().next().unwrap_or("").trim();
            if let Some(stripped) = line.strip_prefix('<').and_then(|r| r.strip_suffix('>')) {
                return Some(stripped.trim().to_string());
            }
            if !line.is_empty() {
                // Stop before " to " if inline
                let val = if let Some(to_idx) = line.find(" to ") {
                    line[..to_idx].trim()
                } else {
                    line
                };
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn is_hidden_class_suffix(seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    if let Some(hex) = seg.strip_prefix("0x").or_else(|| seg.strip_prefix("0X")) {
        !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        seg.bytes().all(|b| b.is_ascii_digit())
    }
}

fn is_valid_module_qualifier(seg: &str) -> bool {
    if seg.is_empty() || seg.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(at_idx) = seg.find('@') {
        let name = &seg[..at_idx];
        let version = &seg[at_idx + 1..];
        !name.is_empty() && !version.is_empty() && !version.contains('@')
    } else {
        true
    }
}

fn strip_stack_frame_loader_module_prefix(qual_before_dot: &str) -> Option<String> {
    if qual_before_dot.is_empty() || qual_before_dot.starts_with('/') {
        return None;
    }
    let (base_and_prefix, hidden_suffix) = if let Some(last_slash) = qual_before_dot.rfind('/') {
        let tail = &qual_before_dot[last_slash + 1..];
        let head = &qual_before_dot[..last_slash];
        if !head.is_empty() && !head.ends_with('/') && is_hidden_class_suffix(tail) {
            (head, Some(tail))
        } else {
            (qual_before_dot, None)
        }
    } else {
        (qual_before_dot, None)
    };

    let parts: Vec<&str> = base_and_prefix.split('/').collect();
    let class_base = match parts.as_slice() {
        [class_base] => *class_base,
        [module_part, class_base] => {
            if !is_valid_module_qualifier(module_part) {
                return None;
            }
            *class_base
        }
        [prefix @ .., module_part, class_base] if !prefix.is_empty() => {
            if prefix.iter().any(|p| p.is_empty()) {
                return None;
            }
            if !module_part.is_empty() && !is_valid_module_qualifier(module_part) {
                return None;
            }
            *class_base
        }
        _ => return None,
    };

    if class_base.is_empty()
        || class_base.contains('@')
        || class_base.chars().any(char::is_whitespace)
    {
        return None;
    }

    Some(match hidden_suffix {
        Some(suf) => format!("{class_base}/{suf}"),
        None => class_base.to_string(),
    })
}

fn parse_stack_frame_line(line: &str) -> Option<ParsedStackFrame> {
    let trimmed = line.trim();
    let after_at = trimmed.strip_prefix("at ")?;
    let paren_open = after_at.rfind('(')?;
    let paren_close = after_at.rfind(')')?;
    if paren_close <= paren_open {
        return None;
    }

    let qual = after_at[..paren_open].trim();
    let dot_idx = qual.rfind('.')?;
    let raw_before_dot = qual[..dot_idx].trim();
    let method_name = qual[dot_idx + 1..].trim().to_string();
    if method_name.is_empty() || method_name.contains('/') || method_name.contains('@') {
        return None;
    }
    // Parse full Java 9+ StackTraceElement grammar: [loader/][module[@version]/]class.method
    let class_name = strip_stack_frame_loader_module_prefix(raw_before_dot)?;

    let internal_class_name = class_name.replace('.', "/");
    let is_lambda = method_name.starts_with("lambda$") || class_name.contains("$$Lambda");

    let loc = after_at[paren_open + 1..paren_close].trim();
    let (source_file, line_number) = if loc == "Native Method" || loc == "Unknown Source" {
        (None, None)
    } else if let Some(colon_idx) = loc.rfind(':') {
        let sf = loc[..colon_idx].trim();
        let ln = loc[colon_idx + 1..].trim().parse::<u16>().ok();
        (
            if sf.is_empty() {
                None
            } else {
                Some(sf.to_string())
            },
            ln,
        )
    } else if !loc.is_empty() {
        (Some(loc.to_string()), None)
    } else {
        (None, None)
    };

    Some(ParsedStackFrame {
        class_name,
        internal_class_name,
        method_name,
        source_file,
        line_number,
        is_lambda,
    })
}

fn looks_like_exception_type(token: &str) -> bool {
    if token.is_empty() || token.contains(' ') || token.contains('\t') {
        return false;
    }
    let has_dot = token.contains('.');
    let ends_exc = token.ends_with("Exception")
        || token.ends_with("Error")
        || token.ends_with("Throwable")
        || token.ends_with("Failure");
    (has_dot || ends_exc) && token.chars().all(|c| c.is_alphanumeric() || c == '.' || c == '$')
}

fn parse_exception_header(line: &str) -> Option<(bool, bool, String, Option<String>)> {
    let trimmed = line.trim();
    if trimmed.starts_with("at ") || trimmed.starts_with("... ") {
        return None;
    }
    let (is_caused_by, is_suppressed, rest) = if let Some(r) = trimmed.strip_prefix("Caused by:") {
        (true, false, r.trim())
    } else if let Some(r) = trimmed.strip_prefix("Suppressed:") {
        (false, true, r.trim())
    } else if let Some(r) = trimmed.strip_prefix("Exception in thread ") {
        // Skip thread name `"main" `
        let after_quote = if let Some(q1) = r.find('"') {
            let after_q1 = &r[q1 + 1..];
            if let Some(q2) = after_q1.find('"') {
                after_q1[q2 + 1..].trim()
            } else {
                r.trim()
            }
        } else {
            r.trim()
        };
        (false, false, after_quote)
    } else {
        (false, false, trimmed)
    };

    if let Some(colon_idx) = rest.find(':') {
        let ex_type = rest[..colon_idx].trim();
        if looks_like_exception_type(ex_type) {
            let msg = rest[colon_idx + 1..].trim();
            return Some((
                is_caused_by,
                is_suppressed,
                ex_type.to_string(),
                if msg.is_empty() {
                    None
                } else {
                    Some(msg.to_string())
                },
            ));
        }
    } else if looks_like_exception_type(rest) {
        return Some((is_caused_by, is_suppressed, rest.to_string(), None));
    }

    None
}

fn parse_jvm_stack_trace_internal(trace_text: &str) -> (ParsedCrashTrace, std::ops::Range<usize>) {
    let mut frames = Vec::new();
    let mut blocks: Vec<ExceptionBlock> = Vec::new();
    let mut active_block: Option<ExceptionBlock> = None;
    let mut in_message_continuation = false;
    let mut active_root_indent: Option<usize> = None;
    let mut suppressed_indent: Option<usize> = None;

    for raw_line in trace_text.lines() {
        let indent = raw_line.len().saturating_sub(raw_line.trim_start().len());
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            in_message_continuation = false;
            continue;
        }

        if let Some(frame) = parse_stack_frame_line(trimmed) {
            in_message_continuation = false;
            if active_block.is_none() {
                active_block = Some(ExceptionBlock {
                    exception_type: None,
                    message: None,
                    frame_start_idx: frames.len(),
                    frame_end_idx: frames.len(),
                    is_caused_by: false,
                    is_suppressed: false,
                });
            }
            frames.push(frame);
            if let Some(blk) = active_block.as_mut() {
                blk.frame_end_idx = frames.len();
            }
            continue;
        }

        if trimmed.starts_with("... ") && trimmed.ends_with(" more") {
            in_message_continuation = false;
            continue;
        }

        if let Some((is_caused_by, header_suppressed, ex_type, msg)) =
            parse_exception_header(trimmed)
        {
            if let Some(prev) = active_block.take() {
                blocks.push(prev);
            }
            let eff_suppressed = if header_suppressed {
                suppressed_indent = Some(indent);
                true
            } else if is_caused_by {
                if suppressed_indent
                    .map_or(false, |si| indent >= si && active_root_indent.map_or(true, |ri| si > ri))
                {
                    true
                } else {
                    suppressed_indent = None;
                    false
                }
            } else {
                suppressed_indent = None;
                active_root_indent = Some(indent);
                false
            };
            if active_root_indent.is_none() && !eff_suppressed {
                active_root_indent = Some(indent);
            }
            active_block = Some(ExceptionBlock {
                exception_type: Some(ex_type),
                message: msg,
                frame_start_idx: frames.len(),
                frame_end_idx: frames.len(),
                is_caused_by,
                is_suppressed: eff_suppressed,
            });
            in_message_continuation = true;
            continue;
        }

        if in_message_continuation {
            if let Some(blk) = active_block.as_mut() {
                match blk.message.as_mut() {
                    Some(m) => {
                        m.push('\n');
                        m.push_str(trimmed);
                    }
                    None => blk.message = Some(trimmed.to_string()),
                }
            }
        }
    }

    if let Some(last) = active_block.take() {
        blocks.push(last);
    }

    // Select the active exception chain (root cause + outer Caused by: wrappers),
    // excluding Suppressed: blocks and stopping before any subsequent independent trace.
    let chosen = blocks.iter().position(|b| !b.is_suppressed).map(|start| {
        let has_header = blocks[start].exception_type.is_some();
        let mut best_idx = start;
        for (offset, b) in blocks[start..].iter().enumerate().skip(1) {
            if !b.is_caused_by && !b.is_suppressed && has_header {
                break;
            }
            if !b.is_suppressed && b.is_caused_by {
                best_idx = start + offset;
            }
        }
        &blocks[best_idx]
    });

    let exception_type = chosen.and_then(|b| b.exception_type.clone());
    let message = chosen.and_then(|b| b.message.clone());
    let npe_hint = message.as_deref().and_then(parse_npe_hint);
    let assertion_actual = message.as_deref().and_then(parse_assertion_actual);
    let frame_range = chosen
        .map(|b| b.frame_start_idx..b.frame_end_idx)
        .unwrap_or(0..0);

    (
        ParsedCrashTrace {
            exception_type,
            message,
            npe_hint,
            assertion_actual,
            frames,
        },
        frame_range,
    )
}

pub fn parse_jvm_stack_trace(trace_text: &str) -> ParsedCrashTrace {
    parse_jvm_stack_trace_internal(trace_text).0
}

// ---------------------------------------------------------------------------
// 2. CFG + Post-Dominator CDG + Abstract Stack/Local Def-Use
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct BasicBlock {
    start_idx: usize,
    end_idx: usize,
    normal_succs: Vec<usize>,
    succs: Vec<usize>,
}

#[derive(Clone, Debug)]
struct MethodAnalysis {
    insns: Vec<Instruction>,
    bci_to_idx: HashMap<u32, usize>,
    insn_to_block: Vec<usize>,
    /// Control-dependence predecessors (terminator BCIs) for each block.
    cdg_block_preds: Vec<Vec<u32>>,
    /// Backward data-dependence producer BCIs for each instruction index.
    data_deps: Vec<Vec<u32>>,
    /// True if instruction is a parameter load whose value did not originate from an in-method store.
    is_unmodified_param_load: Vec<bool>,
    /// Producers per argument slot at each instruction index (for inter-frame callsite slicing).
    call_arg_producers: HashMap<u32, Vec<BTreeSet<u32>>>,
    /// Producers for the arrayref operand at each `*ALOAD` / `*ASTORE` BCI.
    array_ref_producers: HashMap<u32, BTreeSet<u32>>,
}

fn branch_target_bci(insn: &Instruction) -> Option<u32> {
    if let Operand::Branch(offset) = insn.operand {
        let target = i64::from(insn.bci) + i64::from(offset);
        u32::try_from(target).ok()
    } else {
        None
    }
}

fn switch_targets_bci(insn: &Instruction) -> Vec<u32> {
    let mut out = Vec::new();
    match &insn.operand {
        Operand::TableSwitch {
            default_offset,
            offsets,
            ..
        } => {
            if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(*default_offset)) {
                out.push(t);
            }
            for &off in offsets {
                if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(off)) {
                    out.push(t);
                }
            }
        }
        Operand::LookupSwitch {
            default_offset,
            pairs,
        } => {
            if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(*default_offset)) {
                out.push(t);
            }
            for &(_, off) in pairs {
                if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(off)) {
                    out.push(t);
                }
            }
        }
        _ => {}
    }
    out
}

fn build_cfg(
    insns: &[Instruction],
    bci_to_idx: &HashMap<u32, usize>,
    code: &CodeView<'_>,
) -> (Vec<BasicBlock>, Vec<usize>, HashSet<usize>) {
    let n = insns.len();
    if n == 0 {
        return (Vec::new(), Vec::new(), HashSet::new());
    }

    let mut is_leader = vec![false; n];
    is_leader[0] = true;
    for eh in &code.exception_table {
        if let Some(&h_idx) = bci_to_idx.get(&u32::from(eh.handler_pc)) {
            is_leader[h_idx] = true;
        }
    }

    for (idx, insn) in insns.iter().enumerate() {
        let op = insn.opcode;
        if is_cond_branch(op) || is_uncond_branch(op) || op == OP_JSR || op == OP_JSR_W {
            if let Some(target_bci) = branch_target_bci(insn) {
                if let Some(&t_idx) = bci_to_idx.get(&target_bci) {
                    is_leader[t_idx] = true;
                }
            }
            if idx + 1 < n {
                is_leader[idx + 1] = true;
            }
        } else if is_switch(op) {
            for target_bci in switch_targets_bci(insn) {
                if let Some(&t_idx) = bci_to_idx.get(&target_bci) {
                    is_leader[t_idx] = true;
                }
            }
            if idx + 1 < n {
                is_leader[idx + 1] = true;
            }
        } else if is_return_or_throw(op) && idx + 1 < n {
            is_leader[idx + 1] = true;
        }
    }

    let mut blocks = Vec::new();
    let mut insn_to_block = vec![0usize; n];
    let mut start = 0usize;
    while start < n {
        let mut end = start;
        while end + 1 < n && !is_leader[end + 1] {
            end += 1;
        }
        let block_id = blocks.len();
        for item in &mut insn_to_block[start..=end] {
            *item = block_id;
        }
        blocks.push(BasicBlock {
            start_idx: start,
            end_idx: end,
            normal_succs: Vec::new(),
            succs: Vec::new(),
        });
        start = end + 1;
    }

    let exit_block = blocks.len();
    for b_id in 0..blocks.len() {
        let end_idx = blocks[b_id].end_idx;
        let last = &insns[end_idx];
        let op = last.opcode;

        let mut normal_succs = BTreeSet::new();
        if is_cond_branch(op) {
            if let Some(target_bci) = branch_target_bci(last) {
                if let Some(&t_idx) = bci_to_idx.get(&target_bci) {
                    normal_succs.insert(insn_to_block[t_idx]);
                }
            }
            if end_idx + 1 < n {
                normal_succs.insert(insn_to_block[end_idx + 1]);
            } else {
                normal_succs.insert(exit_block);
            }
        } else if is_uncond_branch(op) {
            if let Some(target_bci) = branch_target_bci(last) {
                if let Some(&t_idx) = bci_to_idx.get(&target_bci) {
                    normal_succs.insert(insn_to_block[t_idx]);
                }
            }
        } else if is_switch(op) {
            for target_bci in switch_targets_bci(last) {
                if let Some(&t_idx) = bci_to_idx.get(&target_bci) {
                    normal_succs.insert(insn_to_block[t_idx]);
                }
            }
        } else if is_return_or_throw(op) {
            normal_succs.insert(exit_block);
        } else if end_idx + 1 < n {
            normal_succs.insert(insn_to_block[end_idx + 1]);
        } else {
            normal_succs.insert(exit_block);
        }

        let mut succs = normal_succs.clone();
        for eh in &code.exception_table {
            let blk_start_bci = insns[blocks[b_id].start_idx].bci;
            let blk_end_bci = insns[end_idx].bci;
            if blk_end_bci >= u32::from(eh.start_pc) && blk_start_bci < u32::from(eh.end_pc) {
                if let Some(&h_idx) = bci_to_idx.get(&u32::from(eh.handler_pc)) {
                    succs.insert(insn_to_block[h_idx]);
                }
            }
        }

        blocks[b_id].normal_succs = normal_succs.into_iter().collect();
        blocks[b_id].succs = succs.into_iter().collect();
    }

    let mut handler_blocks = HashSet::new();
    for eh in &code.exception_table {
        if let Some(&h_idx) = bci_to_idx.get(&u32::from(eh.handler_pc)) {
            handler_blocks.insert(insn_to_block[h_idx]);
        }
    }

    (blocks, insn_to_block, handler_blocks)
}

struct PostDomTree {
    ipdom: Vec<usize>,
    tin: Vec<usize>,
    tout: Vec<usize>,
}

fn chk_intersect(
    mut f1: usize,
    mut f2: usize,
    ipdom: &[usize],
    rpo_num: &[usize],
) -> usize {
    let limit = ipdom.len() + 2;
    let mut steps = 0usize;
    while f1 != f2 && steps < limit {
        while rpo_num[f1] > rpo_num[f2] {
            let next = ipdom[f1];
            if next == usize::MAX || next == f1 {
                return f2;
            }
            f1 = next;
            steps += 1;
            if steps >= limit {
                return f1;
            }
        }
        while rpo_num[f2] > rpo_num[f1] {
            let next = ipdom[f2];
            if next == usize::MAX || next == f2 {
                return f1;
            }
            f2 = next;
            steps += 1;
            if steps >= limit {
                return f2;
            }
        }
    }
    f1
}

impl PostDomTree {
    /// Cooper-Harvey-Kennedy iterative immediate post-dominator tree over the reversed CFG
    /// (rooted at virtual exit `exit_id = blocks.len()`), plus Euler tour `[tin, tout]`
    /// for O(1) post-dominance queries and O(B) space.
    fn build(blocks: &[BasicBlock]) -> Self {
        let num_blocks = blocks.len();
        let exit_id = num_blocks;
        let total_nodes = num_blocks + 1;

        let mut fwd_succs: Vec<Vec<usize>> = vec![Vec::new(); total_nodes];
        let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new(); total_nodes];
        for (b_id, blk) in blocks.iter().enumerate() {
            for &s_id in &blk.normal_succs {
                if s_id < total_nodes && !fwd_succs[b_id].contains(&s_id) {
                    fwd_succs[b_id].push(s_id);
                    rev_adj[s_id].push(b_id);
                }
            }
        }

        let mut can_reach_exit = vec![false; total_nodes];
        let mut q = VecDeque::new();
        can_reach_exit[exit_id] = true;
        q.push_back(exit_id);
        while let Some(u) = q.pop_front() {
            for &p in &rev_adj[u] {
                if !can_reach_exit[p] {
                    can_reach_exit[p] = true;
                    q.push_back(p);
                }
            }
        }

        // Connect any exitless SCC / infinite-loop tail gracefully to exit_id so every block
        // is reachable from exit_id in the reversed CFG.
        for u in (0..num_blocks).rev() {
            if !can_reach_exit[u] {
                fwd_succs[u].push(exit_id);
                rev_adj[exit_id].push(u);
                can_reach_exit[u] = true;
                q.push_back(u);
                while let Some(curr) = q.pop_front() {
                    for &p in &rev_adj[curr] {
                        if !can_reach_exit[p] {
                            can_reach_exit[p] = true;
                            q.push_back(p);
                        }
                    }
                }
            }
        }

        // Iterative postorder DFS on rev_adj from exit_id; reverse for RPO.
        let mut visited = vec![false; total_nodes];
        let mut postorder = Vec::with_capacity(total_nodes);
        let mut dfs_stack: Vec<(usize, usize)> = Vec::with_capacity(total_nodes);
        visited[exit_id] = true;
        dfs_stack.push((exit_id, 0));
        while let Some((node, next_idx)) = dfs_stack.last_mut() {
            let u = *node;
            let idx = *next_idx;
            if idx < rev_adj[u].len() {
                *next_idx += 1;
                let v = rev_adj[u][idx];
                if !visited[v] {
                    visited[v] = true;
                    dfs_stack.push((v, 0));
                }
            } else {
                postorder.push(u);
                dfs_stack.pop();
            }
        }
        postorder.reverse();
        let rpo = postorder;
        let mut rpo_num = vec![usize::MAX; total_nodes];
        for (idx, &node) in rpo.iter().enumerate() {
            rpo_num[node] = idx;
        }

        const UNDEF: usize = usize::MAX;
        let mut ipdom = vec![UNDEF; total_nodes];
        ipdom[exit_id] = exit_id;

        let mut changed = true;
        let mut iters = 0usize;
        let max_iters = total_nodes + 16;
        while changed && iters < max_iters {
            changed = false;
            iters += 1;
            for &b in rpo.iter().skip(1) {
                let mut new_ipdom = UNDEF;
                for &p in &fwd_succs[b] {
                    if ipdom[p] != UNDEF {
                        if new_ipdom == UNDEF {
                            new_ipdom = p;
                        } else {
                            new_ipdom = chk_intersect(p, new_ipdom, &ipdom, &rpo_num);
                        }
                    }
                }
                if new_ipdom != UNDEF && ipdom[b] != new_ipdom {
                    ipdom[b] = new_ipdom;
                    changed = true;
                }
            }
        }

        let mut children = vec![Vec::new(); total_nodes];
        for b in 0..num_blocks {
            let parent = ipdom[b];
            if parent < total_nodes && parent != b {
                children[parent].push(b);
            }
        }

        let mut tin = vec![0usize; total_nodes];
        let mut tout = vec![0usize; total_nodes];
        let mut timer = 0usize;
        let mut tour_stack: Vec<(usize, usize)> = Vec::with_capacity(total_nodes);
        tin[exit_id] = timer;
        timer += 1;
        tour_stack.push((exit_id, 0));
        while let Some((node, next_idx)) = tour_stack.last_mut() {
            let u = *node;
            let idx = *next_idx;
            if idx < children[u].len() {
                *next_idx += 1;
                let child = children[u][idx];
                tin[child] = timer;
                timer += 1;
                tour_stack.push((child, 0));
            } else {
                tout[u] = timer;
                timer += 1;
                tour_stack.pop();
            }
        }

        Self { ipdom, tin, tout }
    }

    /// Returns true iff `dom` post-dominates `node` (inclusive).
    fn post_dominates(&self, dom: usize, node: usize) -> bool {
        if dom >= self.tin.len() || node >= self.tin.len() {
            return false;
        }
        if self.tout[dom] == 0 || self.tout[node] == 0 {
            return dom == node;
        }
        self.tin[dom] <= self.tin[node] && self.tout[node] <= self.tout[dom]
    }
}

fn compute_cdg(insns: &[Instruction], blocks: &[BasicBlock]) -> Vec<Vec<u32>> {
    let num_blocks = blocks.len();
    if num_blocks == 0 {
        return Vec::new();
    }

    let pdom_tree = PostDomTree::build(blocks);

    // Block y is control-dependent on branch block x iff:
    // there exists normal edge x -> s such that y post-dominates s, and !(y post-dominates x && y != x).
    let mut cdg_preds = vec![BTreeSet::new(); num_blocks];
    for (x, x_blk) in blocks.iter().enumerate() {
        let term_op = insns[x_blk.end_idx].opcode;
        if x_blk.normal_succs.len() <= 1 || (!is_cond_branch(term_op) && !is_switch(term_op)) {
            continue;
        }
        let term_bci = insns[x_blk.end_idx].bci;
        let stop = pdom_tree.ipdom[x];
        for &s_id in &x_blk.normal_succs {
            if s_id >= num_blocks {
                continue;
            }
            let mut runner = s_id;
            while runner < num_blocks && runner != stop {
                if runner == x || !pdom_tree.post_dominates(runner, x) {
                    cdg_preds[runner].insert(term_bci);
                } else {
                    break;
                }
                let next = pdom_tree.ipdom[runner];
                if next == runner || next == usize::MAX {
                    break;
                }
                runner = next;
            }
        }
    }

    cdg_preds
        .into_iter()
        .map(|set| set.into_iter().collect())
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StackVal {
    producers: BTreeSet<u32>,
    is_cat2: bool,
}

impl StackVal {
    fn from_bci(bci: u32, is_cat2: bool) -> Self {
        let mut producers = BTreeSet::new();
        producers.insert(bci);
        Self { producers, is_cat2 }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct DataflowState {
    stack: Vec<StackVal>,
    locals: BTreeMap<u16, BTreeSet<u32>>,
    /// Local indices that have been written by a `*STORE` / `IINC` along reaching paths.
    written_locals: BTreeSet<u16>,
}

impl DataflowState {
    fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        let min_len = self.stack.len().min(other.stack.len());
        for i in 0..min_len {
            let s_idx = self.stack.len() - 1 - i;
            let o_idx = other.stack.len() - 1 - i;
            for &p in &other.stack[o_idx].producers {
                if self.stack[s_idx].producers.insert(p) {
                    changed = true;
                }
            }
            if other.stack[o_idx].is_cat2 && !self.stack[s_idx].is_cat2 {
                self.stack[s_idx].is_cat2 = true;
                changed = true;
            }
        }

        for (&slot, prods) in &other.locals {
            let entry = self.locals.entry(slot).or_default();
            for &p in prods {
                if entry.insert(p) {
                    changed = true;
                }
            }
        }

        for &w in &other.written_locals {
            if self.written_locals.insert(w) {
                changed = true;
            }
        }

        changed
    }
}

fn local_load_slot(insn: &Instruction) -> Option<(u16, bool)> {
    match insn.opcode {
        OP_ILOAD | OP_FLOAD | OP_ALOAD => match insn.operand {
            Operand::Local(idx) => Some((idx, false)),
            Operand::UByte(idx) => Some((u16::from(idx), false)),
            _ => None,
        },
        OP_LLOAD | OP_DLOAD => match insn.operand {
            Operand::Local(idx) => Some((idx, true)),
            Operand::UByte(idx) => Some((u16::from(idx), true)),
            _ => None,
        },
        op if (OP_ILOAD_0..=OP_ILOAD_3).contains(&op) => Some((u16::from(op - OP_ILOAD_0), false)),
        op if (OP_LLOAD_0..=OP_LLOAD_3).contains(&op) => Some((u16::from(op - OP_LLOAD_0), true)),
        op if (OP_FLOAD_0..=OP_FLOAD_3).contains(&op) => Some((u16::from(op - OP_FLOAD_0), false)),
        op if (OP_DLOAD_0..=OP_DLOAD_3).contains(&op) => Some((u16::from(op - OP_DLOAD_0), true)),
        op if (OP_ALOAD_0..=OP_ALOAD_3).contains(&op) => Some((u16::from(op - OP_ALOAD_0), false)),
        _ => None,
    }
}

fn local_store_slot(insn: &Instruction) -> Option<u16> {
    match insn.opcode {
        OP_ISTORE | OP_LSTORE | OP_FSTORE | OP_DSTORE | OP_ASTORE => match insn.operand {
            Operand::Local(idx) => Some(idx),
            Operand::UByte(idx) => Some(u16::from(idx)),
            _ => None,
        },
        op if (OP_ISTORE_0..=OP_ISTORE_3).contains(&op) => Some(u16::from(op - OP_ISTORE_0)),
        op if (OP_LSTORE_0..=OP_LSTORE_3).contains(&op) => Some(u16::from(op - OP_LSTORE_0)),
        op if (OP_FSTORE_0..=OP_FSTORE_3).contains(&op) => Some(u16::from(op - OP_FSTORE_0)),
        op if (OP_DSTORE_0..=OP_DSTORE_3).contains(&op) => Some(u16::from(op - OP_DSTORE_0)),
        op if (OP_ASTORE_0..=OP_ASTORE_3).contains(&op) => Some(u16::from(op - OP_ASTORE_0)),
        _ => None,
    }
}

fn pop_n_deps(stack: &mut Vec<StackVal>, count: usize, deps: &mut BTreeSet<u32>) {
    for _ in 0..count {
        if let Some(val) = stack.pop() {
            deps.extend(val.producers);
        }
    }
}

fn is_cat2_desc(desc: &str) -> bool {
    desc == "J" || desc == "D"
}

const MIN_SIMULATED_STACK_CAP: usize = 128;
const MAX_SIMULATED_STACK_CAP: usize = 8192;

fn simulated_stack_cap(max_stack: u16) -> usize {
    usize::from(max_stack).clamp(MIN_SIMULATED_STACK_CAP, MAX_SIMULATED_STACK_CAP)
}

fn step_instruction(
    insn: &Instruction,
    cv: &ClassView<'_>,
    state: &mut DataflowState,
    param_slots: u16,
    stack_cap: usize,
    deps_out: &mut BTreeSet<u32>,
    is_unmodified_param: &mut bool,
    call_args_out: &mut Option<Vec<BTreeSet<u32>>>,
    array_ref_out: &mut Option<BTreeSet<u32>>,
) {
    let op = insn.opcode;
    let bci = insn.bci;
    let stack = &mut state.stack;

    if let Some((slot, is_cat2)) = local_load_slot(insn) {
        if let Some(prods) = state.locals.get(&slot) {
            deps_out.extend(prods);
        }
        if slot < param_slots && !state.written_locals.contains(&slot) {
            *is_unmodified_param = true;
        }
        stack.push(StackVal::from_bci(bci, is_cat2));
        return;
    }

    if let Some(slot) = local_store_slot(insn) {
        let mut stored_prods = BTreeSet::new();
        stored_prods.insert(bci);
        if let Some(val) = stack.pop() {
            deps_out.extend(&val.producers);
            stored_prods.extend(val.producers);
        }
        state.locals.insert(slot, stored_prods);
        state.written_locals.insert(slot);
        return;
    }

    match op {
        OP_NOP => {}
        OP_ACONST_NULL..=OP_SIPUSH => {
            let is_cat2 = matches!(op, 0x09 | 0x0A | 0x0E | 0x0F); // lconst / dconst
            stack.push(StackVal::from_bci(bci, is_cat2));
        }
        OP_LDC | OP_LDC_W => stack.push(StackVal::from_bci(bci, false)),
        OP_LDC2_W => stack.push(StackVal::from_bci(bci, true)),
        op if is_array_load(op) => {
            if let Some(idx_val) = stack.pop() {
                deps_out.extend(idx_val.producers);
            }
            if let Some(arr_val) = stack.pop() {
                deps_out.extend(&arr_val.producers);
                *array_ref_out = Some(arr_val.producers);
            }
            let is_cat2 = op == OP_LALOAD || op == OP_DALOAD;
            stack.push(StackVal::from_bci(bci, is_cat2));
        }
        op if is_array_store(op) => {
            if let Some(val) = stack.pop() {
                deps_out.extend(val.producers);
            }
            if let Some(idx_val) = stack.pop() {
                deps_out.extend(idx_val.producers);
            }
            if let Some(arr_val) = stack.pop() {
                deps_out.extend(&arr_val.producers);
                *array_ref_out = Some(arr_val.producers);
            }
        }
        OP_POP => {
            let _ = stack.pop();
        }
        OP_POP2 => {
            if let Some(v1) = stack.pop() {
                if !v1.is_cat2 {
                    let _ = stack.pop();
                }
            }
        }
        OP_DUP => {
            if let Some(v1) = stack.last().cloned() {
                stack.push(v1);
            }
        }
        OP_DUP_X1 => {
            if let (Some(v1), Some(v2)) = (stack.pop(), stack.pop()) {
                stack.push(v1.clone());
                stack.push(v2);
                stack.push(v1);
            }
        }
        OP_DUP_X2 => {
            if let (Some(v1), Some(v2)) = (stack.pop(), stack.pop()) {
                if v2.is_cat2 {
                    stack.push(v1.clone());
                    stack.push(v2);
                    stack.push(v1);
                } else if let Some(v3) = stack.pop() {
                    stack.push(v1.clone());
                    stack.push(v3);
                    stack.push(v2);
                    stack.push(v1);
                } else {
                    stack.push(v2);
                    stack.push(v1);
                }
            }
        }
        OP_DUP2 => {
            if let Some(v1) = stack.pop() {
                if v1.is_cat2 {
                    stack.push(v1.clone());
                    stack.push(v1);
                } else if let Some(v2) = stack.pop() {
                    stack.push(v2.clone());
                    stack.push(v1.clone());
                    stack.push(v2);
                    stack.push(v1);
                } else {
                    stack.push(v1.clone());
                    stack.push(v1);
                }
            }
        }
        OP_DUP2_X1 => {
            if let (Some(v1), Some(v2)) = (stack.pop(), stack.pop()) {
                if v1.is_cat2 {
                    stack.push(v1.clone());
                    stack.push(v2);
                    stack.push(v1);
                } else if let Some(v3) = stack.pop() {
                    stack.push(v2.clone());
                    stack.push(v1.clone());
                    stack.push(v3);
                    stack.push(v2);
                    stack.push(v1);
                } else {
                    stack.push(v2);
                    stack.push(v1);
                }
            }
        }
        OP_DUP2_X2 => {
            if let (Some(v1), Some(v2)) = (stack.pop(), stack.pop()) {
                if v1.is_cat2 && v2.is_cat2 {
                    // Form 4: ..., v2(cat2), v1(cat2) -> ..., v1, v2, v1
                    stack.push(v1.clone());
                    stack.push(v2);
                    stack.push(v1);
                } else if v1.is_cat2 {
                    // Form 2: ..., v3(cat1), v2(cat1), v1(cat2) -> ..., v1, v3, v2, v1
                    if let Some(v3) = stack.pop() {
                        stack.push(v1.clone());
                        stack.push(v3);
                        stack.push(v2);
                        stack.push(v1);
                    } else {
                        stack.push(v2);
                        stack.push(v1);
                    }
                } else if let Some(v3) = stack.pop() {
                    if v3.is_cat2 {
                        // Form 3: ..., v3(cat2), v2(cat1), v1(cat1) -> ..., v2, v1, v3, v2, v1
                        stack.push(v2.clone());
                        stack.push(v1.clone());
                        stack.push(v3);
                        stack.push(v2);
                        stack.push(v1);
                    } else if let Some(v4) = stack.pop() {
                        // Form 1: ..., v4(cat1), v3(cat1), v2(cat1), v1(cat1) -> ..., v2, v1, v4, v3, v2, v1
                        stack.push(v2.clone());
                        stack.push(v1.clone());
                        stack.push(v4);
                        stack.push(v3);
                        stack.push(v2);
                        stack.push(v1);
                    } else {
                        stack.push(v3);
                        stack.push(v2);
                        stack.push(v1);
                    }
                } else {
                    stack.push(v2);
                    stack.push(v1);
                }
            }
        }
        OP_SWAP => {
            if let (Some(v1), Some(v2)) = (stack.pop(), stack.pop()) {
                stack.push(v1);
                stack.push(v2);
            }
        }
        OP_IADD..=OP_LXOR => {
            if (OP_INEG..=OP_DNEG).contains(&op) {
                pop_n_deps(stack, 1, deps_out);
                let is_cat2 = op == OP_LNEG || op == OP_DNEG;
                stack.push(StackVal::from_bci(bci, is_cat2));
            } else {
                pop_n_deps(stack, 2, deps_out);
                let is_cat2 = matches!(
                    op,
                    0x61 | 0x63
                        | 0x65
                        | 0x67
                        | 0x69
                        | 0x6B
                        | 0x6D
                        | 0x6F
                        | 0x71
                        | 0x73
                        | 0x79
                        | 0x7B
                        | 0x7D
                        | 0x7F
                        | 0x81
                        | 0x83
                );
                stack.push(StackVal::from_bci(bci, is_cat2));
            }
        }
        OP_IINC => {
            let slot = match insn.operand {
                Operand::Iinc { index, .. } => Some(index),
                _ => None,
            };
            if let Some(idx) = slot {
                if let Some(prods) = state.locals.get(&idx) {
                    deps_out.extend(prods);
                }
                state.locals.entry(idx).or_default().insert(bci);
                state.written_locals.insert(idx);
            }
        }
        OP_I2L..=OP_I2S => {
            pop_n_deps(stack, 1, deps_out);
            let is_cat2 = matches!(op, OP_I2L | OP_I2D | OP_F2L | OP_F2D | OP_D2L | OP_L2D);
            stack.push(StackVal::from_bci(bci, is_cat2));
        }
        OP_LCMP..=OP_DCMPG => {
            pop_n_deps(stack, 2, deps_out);
            stack.push(StackVal::from_bci(bci, false));
        }
        op if (OP_IFEQ..=OP_IFLE).contains(&op) || op == OP_IFNULL || op == OP_IFNONNULL => {
            pop_n_deps(stack, 1, deps_out);
        }
        op if (OP_IF_ICMPEQ..=OP_IF_ACMPNE).contains(&op) => {
            pop_n_deps(stack, 2, deps_out);
        }
        OP_GOTO | OP_GOTO_W | OP_RET | OP_RETURN => {}
        OP_JSR | OP_JSR_W => {
            stack.push(StackVal::from_bci(bci, false));
        }
        OP_TABLESWITCH | OP_LOOKUPSWITCH => {
            pop_n_deps(stack, 1, deps_out);
        }
        op if (OP_IRETURN..0xB1).contains(&op) || op == OP_ATHROW => {
            pop_n_deps(stack, 1, deps_out);
        }
        OP_GETSTATIC => {
            let is_cat2 = match insn.operand {
                Operand::CpIndex(idx) => cv
                    .cp
                    .member_ref(idx)
                    .ok()
                    .map(|mr| is_cat2_desc(mr.descriptor.as_ref()))
                    .unwrap_or(false),
                _ => false,
            };
            stack.push(StackVal::from_bci(bci, is_cat2));
        }
        OP_PUTSTATIC => {
            pop_n_deps(stack, 1, deps_out);
        }
        OP_GETFIELD => {
            pop_n_deps(stack, 1, deps_out);
            let is_cat2 = match insn.operand {
                Operand::CpIndex(idx) => cv
                    .cp
                    .member_ref(idx)
                    .ok()
                    .map(|mr| is_cat2_desc(mr.descriptor.as_ref()))
                    .unwrap_or(false),
                _ => false,
            };
            stack.push(StackVal::from_bci(bci, is_cat2));
        }
        OP_PUTFIELD => {
            pop_n_deps(stack, 2, deps_out);
        }
        op if is_invoke(op) => {
            let (has_receiver, desc_opt) = match (op, &insn.operand) {
                (OP_INVOKESTATIC, Operand::CpIndex(idx)) => (
                    false,
                    cv.cp
                        .member_ref(*idx)
                        .ok()
                        .map(|mr| mr.descriptor.into_owned()),
                ),
                (OP_INVOKEINTERFACE, Operand::InvokeInterface { cp_index, .. }) => (
                    true,
                    cv.cp
                        .member_ref(*cp_index)
                        .ok()
                        .map(|mr| mr.descriptor.into_owned()),
                ),
                (OP_INVOKEDYNAMIC, Operand::CpIndex(idx))
                | (OP_INVOKEDYNAMIC, Operand::InvokeDynamic { cp_index: idx }) => (
                    false,
                    cv.cp
                        .invoke_dynamic(*idx)
                        .ok()
                        .map(|indy| indy.descriptor.into_owned()),
                ),
                (_, Operand::CpIndex(idx)) => (
                    true,
                    cv.cp
                        .member_ref(*idx)
                        .ok()
                        .map(|mr| mr.descriptor.into_owned()),
                ),
                _ => (op != OP_INVOKESTATIC && op != OP_INVOKEDYNAMIC, None),
            };
            let param_cnt = desc_opt
                .as_deref()
                .map(|d| descriptor_param_count(d) as usize)
                .unwrap_or(0);
            let total_pops = param_cnt + usize::from(has_receiver);
            let mut popped = Vec::with_capacity(total_pops);
            for _ in 0..total_pops {
                if let Some(val) = stack.pop() {
                    deps_out.extend(&val.producers);
                    popped.push(val.producers);
                } else {
                    popped.push(BTreeSet::new());
                }
            }
            popped.reverse();
            *call_args_out = Some(popped);

            let ret_type = desc_opt
                .as_deref()
                .and_then(|d| d.rsplit(')').next())
                .unwrap_or("V");
            if ret_type != "V" {
                stack.push(StackVal::from_bci(bci, is_cat2_desc(ret_type)));
            }
        }
        OP_NEW => {
            stack.push(StackVal::from_bci(bci, false));
        }
        OP_NEWARRAY | OP_ANEWARRAY | OP_ARRAYLENGTH | OP_CHECKCAST | OP_INSTANCEOF => {
            pop_n_deps(stack, 1, deps_out);
            stack.push(StackVal::from_bci(bci, false));
        }
        OP_MONITORENTER | OP_MONITOREXIT => {
            pop_n_deps(stack, 1, deps_out);
        }
        OP_MULTIANEWARRAY => {
            let dims = match insn.operand {
                Operand::MultiANewArray { dimensions, .. } => usize::from(dimensions),
                _ => 1,
            };
            pop_n_deps(stack, dims, deps_out);
            stack.push(StackVal::from_bci(bci, false));
        }
        _ => {}
    }

    if stack.len() > stack_cap {
        let excess = stack.len() - stack_cap;
        stack.drain(0..excess);
    }
}

fn analyze_method(cv: &ClassView<'_>, method: &MethodView<'_>, code: &CodeView<'_>) -> Result<MethodAnalysis> {
    let insns = code.decode_instructions()?;
    let mut bci_to_idx = HashMap::with_capacity(insns.len());
    for (idx, insn) in insns.iter().enumerate() {
        bci_to_idx.insert(insn.bci, idx);
    }

    let (blocks, insn_to_block, handler_blocks) = build_cfg(&insns, &bci_to_idx, code);
    let cdg_block_preds = compute_cdg(&insns, &blocks);

    let is_static = (method.access_flags & ACC_STATIC) != 0;
    let param_slots = descriptor_param_slots(s(&method.descriptor)) as u16 + u16::from(!is_static);
    let stack_cap = simulated_stack_cap(code.max_stack);

    let mut data_deps_sets = vec![BTreeSet::new(); insns.len()];
    let mut is_unmodified_param_load = vec![false; insns.len()];
    let mut call_arg_producers = HashMap::new();
    let mut array_ref_producers: HashMap<u32, BTreeSet<u32>> = HashMap::new();

    if !blocks.is_empty() {
        let mut block_in: Vec<Option<DataflowState>> = vec![None; blocks.len()];
        block_in[0] = Some(DataflowState::default());

        let mut visit_count = vec![0usize; blocks.len()];
        let mut worklist = VecDeque::new();
        worklist.push_back(0usize);

        while let Some(b_id) = worklist.pop_front() {
            if visit_count[b_id] >= 8 {
                continue;
            }
            visit_count[b_id] += 1;

            let mut state = match block_in[b_id].clone() {
                Some(st) => st,
                None => continue,
            };

            let blk = &blocks[b_id];
            for idx in blk.start_idx..=blk.end_idx {
                let mut call_args = None;
                let mut array_ref = None;
                step_instruction(
                    &insns[idx],
                    cv,
                    &mut state,
                    param_slots,
                    stack_cap,
                    &mut data_deps_sets[idx],
                    &mut is_unmodified_param_load[idx],
                    &mut call_args,
                    &mut array_ref,
                );
                if let Some(args) = call_args {
                    let entry = call_arg_producers
                        .entry(insns[idx].bci)
                        .or_insert_with(|| vec![BTreeSet::new(); args.len()]);
                    if entry.len() < args.len() {
                        entry.resize(args.len(), BTreeSet::new());
                    }
                    for (slot, set) in args.into_iter().enumerate() {
                        entry[slot].extend(set);
                    }
                }
                if let Some(arr_prods) = array_ref {
                    array_ref_producers
                        .entry(insns[idx].bci)
                        .or_default()
                        .extend(arr_prods);
                }
            }

            for &succ in &blk.succs {
                if succ >= blocks.len() {
                    continue;
                }
                let incoming = if handler_blocks.contains(&succ) {
                    DataflowState {
                        stack: vec![StackVal::from_bci(insns[blocks[succ].start_idx].bci, false)],
                        locals: state.locals.clone(),
                        written_locals: state.written_locals.clone(),
                    }
                } else {
                    state.clone()
                };
                let changed = match block_in[succ].as_mut() {
                    None => {
                        block_in[succ] = Some(incoming);
                        true
                    }
                    Some(existing) => existing.merge_from(&incoming),
                };
                if changed {
                    worklist.push_back(succ);
                }
            }
        }
    }

    let data_deps = data_deps_sets
        .into_iter()
        .map(|set| set.into_iter().collect())
        .collect();

    Ok(MethodAnalysis {
        insns,
        bci_to_idx,
        insn_to_block,
        cdg_block_preds,
        data_deps,
        is_unmodified_param_load,
        call_arg_producers,
        array_ref_producers,
    })
}

// ---------------------------------------------------------------------------
// 3. Disambiguation, seed_bci, backward slicing, and mutator discovery
// ---------------------------------------------------------------------------

fn invoke_target(cv: &ClassView<'_>, insn: &Instruction) -> Option<(String, String, String)> {
    match (insn.opcode, &insn.operand) {
        (OP_INVOKEVIRTUAL | OP_INVOKESPECIAL | OP_INVOKESTATIC, Operand::CpIndex(idx)) => cv
            .cp
            .member_ref(*idx)
            .ok()
            .map(|mr| (mr.owner.into_owned(), mr.name.into_owned(), mr.descriptor.into_owned())),
        (OP_INVOKEINTERFACE, Operand::InvokeInterface { cp_index, .. }) => cv
            .cp
            .member_ref(*cp_index)
            .ok()
            .map(|mr| (mr.owner.into_owned(), mr.name.into_owned(), mr.descriptor.into_owned())),
        (OP_INVOKEDYNAMIC, Operand::CpIndex(idx))
        | (OP_INVOKEDYNAMIC, Operand::InvokeDynamic { cp_index: idx }) => cv
            .resolve_invokedynamic_target(*idx)
            .map(|lt| (lt.impl_owner, lt.impl_name, lt.impl_descriptor)),
        _ => None,
    }
}

fn field_ref_target(cv: &ClassView<'_>, insn: &Instruction) -> Option<(String, String, String)> {
    match (insn.opcode, &insn.operand) {
        (OP_GETFIELD | OP_PUTFIELD | OP_GETSTATIC | OP_PUTSTATIC, Operand::CpIndex(idx)) => cv
            .cp
            .member_ref(*idx)
            .ok()
            .map(|mr| (mr.owner.into_owned(), mr.name.into_owned(), mr.descriptor.into_owned())),
        _ => None,
    }
}

fn extract_member_simple_name(hint_member: &str) -> String {
    let before_paren = hint_member.split('(').next().unwrap_or(hint_member).trim();
    before_paren
        .rsplit('.')
        .next()
        .unwrap_or(before_paren)
        .trim()
        .to_string()
}

fn pick_seed_bci(
    cv: &ClassView<'_>,
    code: &CodeView<'_>,
    insns: &[Instruction],
    line: Option<u16>,
    trace: &ParsedCrashTrace,
    callee_name: Option<&str>,
    callee_desc: Option<&str>,
) -> u32 {
    let has_line = line.map(|l| !code.bcis_for_line(l).is_empty()).unwrap_or(false);
    let candidate_insns: Vec<&Instruction> = match (line, has_line) {
        (Some(l), true) => insns
            .iter()
            .filter(|i| code.line_for_bci(i.bci) == Some(l))
            .collect(),
        _ => insns.iter().collect(),
    };

    if candidate_insns.is_empty() {
        return 0;
    }

    // Caller frame: match callee invoke.
    if let Some(target_method) = callee_name {
        if let Some(exact) = candidate_insns.iter().find(|i| {
            invoke_target(cv, i)
                .map(|(_, n, d)| n == target_method && callee_desc.map_or(true, |cd| cd == d))
                .unwrap_or(false)
        }) {
            return exact.bci;
        }
        if let Some(by_name) = candidate_insns.iter().find(|i| {
            invoke_target(cv, i)
                .map(|(_, n, _)| n == target_method)
                .unwrap_or(false)
        }) {
            return by_name.bci;
        }
        if let Some(any_invoke) = candidate_insns.iter().find(|i| is_invoke(i.opcode)) {
            return any_invoke.bci;
        }
    }

    // Crash frame: match JEP 358 NPE hint.
    if let Some(hint) = &trace.npe_hint {
        let member_simple = hint
            .field_or_method
            .as_deref()
            .map(extract_member_simple_name);

        match hint.operation.as_str() {
            "invoke" => {
                if let Some(target) = member_simple.as_deref() {
                    if let Some(i) = candidate_insns.iter().find(|i| {
                        is_invoke(i.opcode)
                            && invoke_target(cv, i)
                                .map(|(_, n, _)| n == target)
                                .unwrap_or(false)
                    }) {
                        return i.bci;
                    }
                }
                if let Some(i) = candidate_insns.iter().find(|i| is_invoke(i.opcode)) {
                    return i.bci;
                }
            }
            "read_field" => {
                if let Some(target) = member_simple.as_deref() {
                    if let Some(i) = candidate_insns.iter().find(|i| {
                        (i.opcode == OP_GETFIELD || i.opcode == OP_GETSTATIC)
                            && field_ref_target(cv, i)
                                .map(|(_, n, _)| n == target)
                                .unwrap_or(false)
                    }) {
                        return i.bci;
                    }
                }
                if let Some(i) = candidate_insns
                    .iter()
                    .find(|i| i.opcode == OP_GETFIELD || i.opcode == OP_GETSTATIC)
                {
                    return i.bci;
                }
            }
            "assign_field" => {
                if let Some(target) = member_simple.as_deref() {
                    if let Some(i) = candidate_insns.iter().find(|i| {
                        (i.opcode == OP_PUTFIELD || i.opcode == OP_PUTSTATIC)
                            && field_ref_target(cv, i)
                                .map(|(_, n, _)| n == target)
                                .unwrap_or(false)
                    }) {
                        return i.bci;
                    }
                }
                if let Some(i) = candidate_insns
                    .iter()
                    .find(|i| i.opcode == OP_PUTFIELD || i.opcode == OP_PUTSTATIC)
                {
                    return i.bci;
                }
            }
            "array_load" => {
                if let Some(i) = candidate_insns.iter().find(|i| is_array_load(i.opcode)) {
                    return i.bci;
                }
            }
            "array_store" => {
                if let Some(i) = candidate_insns.iter().find(|i| is_array_store(i.opcode)) {
                    return i.bci;
                }
            }
            "array_length" => {
                if let Some(i) = candidate_insns.iter().find(|i| i.opcode == OP_ARRAYLENGTH) {
                    return i.bci;
                }
            }
            "monitorenter" => {
                if let Some(i) = candidate_insns.iter().find(|i| i.opcode == OP_MONITORENTER) {
                    return i.bci;
                }
            }
            _ => {}
        }
    }

    // Assertion / explicit throw match.
    let is_assertion = trace.assertion_actual.is_some()
        || trace
            .exception_type
            .as_deref()
            .map(|e| e.contains("Assertion"))
            .unwrap_or(false);
    if is_assertion {
        if let Some(i) = candidate_insns.iter().find(|i| {
            is_invoke(i.opcode)
                && invoke_target(cv, i)
                    .map(|(_, n, _)| n.starts_with("assert") || n.starts_with("fail"))
                    .unwrap_or(false)
        }) {
            return i.bci;
        }
    }
    if let Some(i) = candidate_insns.iter().find(|i| i.opcode == OP_ATHROW) {
        return i.bci;
    }

    candidate_insns.last().map(|i| i.bci).unwrap_or(0)
}

fn class_hierarchy_matches(
    class_map: &HashMap<&str, &ClassView<'_>>,
    sub: &str,
    sup: &str,
) -> bool {
    if sub == sup {
        return true;
    }
    let mut cur = sub;
    let mut seen = HashSet::new();
    while seen.insert(cur) {
        let Some(cv) = class_map.get(cur) else {
            break;
        };
        if cv.interfaces.iter().any(|iface| s(iface) == sup) {
            return true;
        }
        match cv.super_class.as_deref() {
            Some(sc) => {
                if sc == sup {
                    return true;
                }
                cur = sc;
            }
            None => break,
        }
    }
    false
}

fn find_class_for_frame<'a>(
    class_map: &HashMap<&'a str, &'a ClassView<'a>>,
    internal_class_name: &str,
) -> Option<&'a ClassView<'a>> {
    if let Some(&cv) = class_map.get(internal_class_name) {
        return Some(cv);
    }
    if let Some(idx) = internal_class_name.find("$$Lambda") {
        let outer = &internal_class_name[..idx];
        return class_map.get(outer).copied();
    }
    if let Some(idx) = internal_class_name.rfind('/') {
        let tail = &internal_class_name[idx + 1..];
        if is_hidden_class_suffix(tail) {
            let base = &internal_class_name[..idx];
            if let Some(&cv) = class_map.get(base) {
                return Some(cv);
            }
        }
    }
    None
}

fn is_shared_collection_or_atomic_read(owner: &str, method: &str) -> bool {
    let is_map_or_col = owner.ends_with("Map")
        || owner.ends_with("List")
        || owner.ends_with("Set")
        || owner.ends_with("Queue")
        || owner.ends_with("Deque")
        || owner.ends_with("Collection");
    if is_map_or_col {
        return matches!(
            method,
            "get" | "containsKey" | "containsValue" | "contains" | "isEmpty" | "size" | "getOrDefault"
                | "poll" | "peek" | "element" | "take"
        );
    }
    if owner.starts_with("java/util/concurrent/atomic/") {
        return matches!(method, "get" | "getOpaque" | "getAcquire" | "getPlain");
    }
    if owner == "java/lang/invoke/VarHandle" {
        return matches!(method, "get" | "getVolatile" | "getAcquire" | "getOpaque");
    }
    false
}

fn is_shared_collection_or_atomic_write(owner: &str, method: &str) -> bool {
    let is_map_or_col = owner.ends_with("Map")
        || owner.ends_with("List")
        || owner.ends_with("Set")
        || owner.ends_with("Queue")
        || owner.ends_with("Deque")
        || owner.ends_with("Collection");
    if is_map_or_col {
        return matches!(
            method,
            "put"
                | "putIfAbsent"
                | "computeIfAbsent"
                | "compute"
                | "merge"
                | "remove"
                | "clear"
                | "add"
                | "addAll"
                | "set"
                | "offer"
                | "poll"
                | "take"
        );
    }
    if owner.starts_with("java/util/concurrent/atomic/") {
        return matches!(
            method,
            "set"
                | "lazySet"
                | "setRelease"
                | "setOpaque"
                | "compareAndSet"
                | "weakCompareAndSet"
                | "getAndSet"
                | "incrementAndGet"
                | "getAndIncrement"
                | "decrementAndGet"
                | "getAndDecrement"
                | "addAndGet"
                | "getAndAdd"
        );
    }
    if owner == "java/lang/invoke/VarHandle" {
        return matches!(
            method,
            "set"
                | "setVolatile"
                | "setRelease"
                | "setOpaque"
                | "compareAndSet"
                | "compareAndExchange"
                | "compareAndExchangeAcquire"
                | "compareAndExchangeRelease"
                | "getAndSet"
                | "getAndSetAcquire"
                | "getAndSetRelease"
                | "getAndAdd"
                | "getAndAddAcquire"
                | "getAndAddRelease"
                | "getAndBitwiseOr"
                | "getAndBitwiseOrAcquire"
                | "getAndBitwiseOrRelease"
                | "getAndBitwiseAnd"
                | "getAndBitwiseAndAcquire"
                | "getAndBitwiseAndRelease"
                | "getAndBitwiseXor"
                | "getAndBitwiseXorAcquire"
                | "getAndBitwiseXorRelease"
        ) || method.starts_with("weakCompareAndSet");
    }
    false
}

fn is_final_primitive_field(
    field_flags: &HashMap<(String, String, String), u16>,
    owner: &str,
    name: &str,
    desc: &str,
) -> bool {
    if let Some(&flags) = field_flags.get(&(owner.to_string(), name.to_string(), desc.to_string())) {
        let is_final = (flags & ACC_FINAL) != 0;
        let is_primitive_or_string = !desc.starts_with('L') && !desc.starts_with('[')
            || desc == "Ljava/lang/String;";
        return is_final && is_primitive_or_string;
    }
    false
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum SharedReadTarget {
    Field {
        owner: String,
        name: String,
        desc: String,
    },
    CollectionOrAtomic {
        owner: String,
        method: String,
        field_key: Option<(String, String, String)>,
    },
    ArrayElement {
        field_key: Option<(String, String, String)>,
    },
}

fn trace_producers_to_field(
    cv: &ClassView<'_>,
    analysis: &MethodAnalysis,
    initial_prods: &BTreeSet<u32>,
) -> Option<(String, String, String)> {
    let mut queue: VecDeque<u32> = initial_prods.iter().copied().collect();
    let mut visited = BTreeSet::new();
    while let Some(p_bci) = queue.pop_front() {
        if !visited.insert(p_bci) {
            continue;
        }
        let Some(&p_idx) = analysis.bci_to_idx.get(&p_bci) else {
            continue;
        };
        let p_insn = &analysis.insns[p_idx];
        if p_insn.opcode == OP_GETFIELD || p_insn.opcode == OP_GETSTATIC {
            if let Some(target) = field_ref_target(cv, p_insn) {
                return Some(target);
            }
        } else if local_load_slot(p_insn).is_some()
            || local_store_slot(p_insn).is_some()
            || p_insn.opcode == OP_CHECKCAST
        {
            for &dep_bci in &analysis.data_deps[p_idx] {
                if !visited.contains(&dep_bci) {
                    queue.push_back(dep_bci);
                }
            }
        }
    }
    None
}

fn callee_slot_to_arg_idx(method: &MethodView<'_>) -> HashMap<u16, usize> {
    let mut map = HashMap::new();
    let is_static = (method.access_flags & ACC_STATIC) != 0;
    let mut slot: u16 = 0;
    let mut arg_idx: usize = 0;
    if !is_static {
        map.insert(slot, arg_idx);
        slot += 1;
        arg_idx += 1;
    }
    for ty in parse_descriptor_param_types(s(&method.descriptor)) {
        map.insert(slot, arg_idx);
        slot += if ty == "J" || ty == "D" { 2 } else { 1 };
        arg_idx += 1;
    }
    map
}

fn caller_seeds_for_tainted_params(
    caller_entry: &ResolvedEntry<'_>,
    caller_seed: u32,
    tainted_params: &BTreeSet<usize>,
) -> Vec<u32> {
    if tainted_params.is_empty() {
        return vec![caller_seed];
    }
    let Some(arg_prods) = caller_entry.analysis.call_arg_producers.get(&caller_seed) else {
        return vec![caller_seed];
    };
    let mut seeds = BTreeSet::new();
    for &param_idx in tainted_params {
        if let Some(prods) = arg_prods.get(param_idx) {
            seeds.extend(prods.iter().copied());
        }
    }
    if seeds.is_empty() {
        return vec![caller_seed];
    }
    if let Some(&seed_idx) = caller_entry.analysis.bci_to_idx.get(&caller_seed) {
        let b_id = caller_entry.analysis.insn_to_block[seed_idx];
        seeds.extend(caller_entry.analysis.cdg_block_preds[b_id].iter().copied());
    }
    seeds.into_iter().collect()
}

fn field_matches_target(
    class_map: &HashMap<&str, &ClassView<'_>>,
    a_owner: &str,
    a_name: &str,
    a_desc: &str,
    b_owner: &str,
    b_name: &str,
    b_desc: &str,
) -> bool {
    a_name == b_name
        && a_desc == b_desc
        && (a_owner == b_owner
            || class_hierarchy_matches(class_map, a_owner, b_owner)
            || class_hierarchy_matches(class_map, b_owner, a_owner))
}

struct ResolvedEntry<'a> {
    cv: &'a ClassView<'a>,
    method: &'a MethodView<'a>,
    code: &'a CodeView<'a>,
    frame: ResolvedFrame,
    analysis: MethodAnalysis,
}

fn resolve_frames<'a>(
    trace: &ParsedCrashTrace,
    frame_range: std::ops::Range<usize>,
    classes: &'a [ClassView<'a>],
    class_map: &HashMap<&'a str, &'a ClassView<'a>>,
) -> Result<Vec<ResolvedEntry<'a>>> {
    let mut resolved = Vec::new();
    let start = frame_range.start.min(trace.frames.len());
    let end = frame_range.end.min(trace.frames.len()).max(start);
    let frame_slice = &trace.frames[start..end];

    // Pre-extract caller invoke targets per frame line to support call-chain continuity.
    let mut caller_invokes: Vec<Vec<(String, String, String)>> = vec![Vec::new(); frame_slice.len()];
    for (idx, frame) in frame_slice.iter().enumerate() {
        let Some(cv) = find_class_for_frame(class_map, &frame.internal_class_name) else {
            continue;
        };
        for m in &cv.methods {
            if s(&m.name) != frame.method_name {
                continue;
            }
            let Some(code) = m.code.as_ref() else {
                continue;
            };
            let Ok(insns) = code.decode_instructions() else {
                continue;
            };
            let has_line = frame
                .line_number
                .map(|l| !code.bcis_for_line(l).is_empty())
                .unwrap_or(false);
            for insn in &insns {
                if let (Some(l), true) = (frame.line_number, has_line) {
                    if code.line_for_bci(insn.bci) != Some(l) {
                        continue;
                    }
                }
                if let Some(t) = invoke_target(cv, insn) {
                    caller_invokes[idx].push(t);
                }
            }
        }
    }

    for (idx, frame) in frame_slice.iter().enumerate() {
        let Some(cv) = find_class_for_frame(class_map, &frame.internal_class_name) else {
            continue;
        };
        let candidates: Vec<&MethodView<'a>> = cv
            .methods
            .iter()
            .filter(|m| s(&m.name) == frame.method_name && m.code.is_some())
            .collect();
        if candidates.is_empty() {
            continue;
        }

        let caller_targets = caller_invokes.get(idx + 1).map(|v| v.as_slice()).unwrap_or(&[]);

        let mut best: Option<(&MethodView<'a>, i32, &'static str)> = None;
        for &m in &candidates {
            let code = m.code.as_ref().expect("filtered has code");
            let line_hit = frame
                .line_number
                .map(|l| !code.bcis_for_line(l).is_empty())
                .unwrap_or(false);
            let call_hit = caller_targets.iter().any(|(o, n, d)| {
                n == s(&m.name)
                    && d == s(&m.descriptor)
                    && (o == s(&cv.this_class)
                        || class_hierarchy_matches(class_map, s(&cv.this_class), o))
            });

            let (score, reason) = match (call_hit, line_hit) {
                (true, true) => (4, "call_chain_and_line_number"),
                (true, false) => (3, "call_chain_invoke"),
                (false, true) => (2, "line_number_table"),
                (false, false) => (1, "method_name_fallback"),
            };

            if best.map_or(true, |(_, bs, _)| score > bs) {
                best = Some((m, score, reason));
            }
        }

        if let Some((method, _, reason)) = best {
            let code = method.code.as_ref().expect("has code");
            let analysis = analyze_method(cv, method, code)?;
            let callee_frame = if idx > 0 { frame_slice.get(idx - 1) } else { None };
            let callee_resolved_desc = resolved
                .last()
                .and_then(|prev: &ResolvedEntry<'a>| {
                    callee_frame.and_then(|cf| {
                        if prev.frame.method_name == cf.method_name {
                            Some(prev.frame.descriptor.as_str())
                        } else {
                            None
                        }
                    })
                });
            let seed_bci = pick_seed_bci(
                cv,
                code,
                &analysis.insns,
                frame.line_number,
                trace,
                callee_frame.map(|cf| cf.method_name.as_str()),
                callee_resolved_desc,
            );
            let class_dot = s(&cv.this_class).replace('/', ".");
            resolved.push(ResolvedEntry {
                cv,
                method,
                code,
                frame: ResolvedFrame {
                    class_name: class_dot,
                    method_name: s(&method.name).to_string(),
                    descriptor: s(&method.descriptor).to_string(),
                    line: frame.line_number.or_else(|| code.line_for_bci(seed_bci)),
                    seed_bci,
                    disambiguated_by: reason.to_string(),
                },
                analysis,
            });
        }
    }

    // Ensure classes slice is referenced cleanly if needed for future checks.
    let _ = classes.len();
    Ok(resolved)
}

fn backward_slice_entry_seeds(
    entry: &ResolvedEntry<'_>,
    seed_bcis: &[u32],
    field_flags: &HashMap<(String, String, String), u16>,
    ef_fields: &BTreeSet<(String, String, String)>,
) -> (
    Vec<u32>,
    bool,
    BTreeSet<usize>,
    BTreeSet<SharedReadTarget>,
    Vec<SurgicalBreakpoint>,
) {
    let analysis = &entry.analysis;
    let mut visited_bcis = BTreeSet::new();
    let mut queue = VecDeque::new();

    for &seed_bci in seed_bcis {
        if analysis.bci_to_idx.contains_key(&seed_bci) && visited_bcis.insert(seed_bci) {
            queue.push_back(seed_bci);
        }
    }

    let slot_to_arg = callee_slot_to_arg_idx(entry.method);
    let mut hit_unmodified_param = false;
    let mut tainted_params = BTreeSet::new();
    while let Some(bci) = queue.pop_front() {
        let Some(&idx) = analysis.bci_to_idx.get(&bci) else {
            continue;
        };
        if analysis.is_unmodified_param_load[idx] {
            hit_unmodified_param = true;
            if let Some((slot, _)) = local_load_slot(&analysis.insns[idx]) {
                if let Some(&arg_idx) = slot_to_arg.get(&slot) {
                    tainted_params.insert(arg_idx);
                }
            }
        }
        for &dep_bci in &analysis.data_deps[idx] {
            if visited_bcis.insert(dep_bci) {
                queue.push_back(dep_bci);
            }
        }
        let b_id = analysis.insn_to_block[idx];
        for &ctrl_bci in &analysis.cdg_block_preds[b_id] {
            if visited_bcis.insert(ctrl_bci) {
                queue.push_back(ctrl_bci);
            }
        }
    }

    let mut reads = BTreeSet::new();
    let mut bps = Vec::new();
    let class_dot = &entry.frame.class_name;
    let method_name = &entry.frame.method_name;
    let descriptor = &entry.frame.descriptor;

    for &bci in &visited_bcis {
        let Some(&idx) = analysis.bci_to_idx.get(&bci) else {
            continue;
        };
        let insn = &analysis.insns[idx];
        match insn.opcode {
            OP_GETFIELD | OP_GETSTATIC => {
                if let Some((owner, name, desc)) = field_ref_target(entry.cv, insn) {
                    let is_ef = ef_fields.contains(&(owner.clone(), name.clone(), desc.clone()));
                    if !is_ef && !is_final_primitive_field(field_flags, &owner, &name, &desc) {
                        let ref_str = format!("{owner}.{name}:{desc}");
                        reads.insert(SharedReadTarget::Field {
                            owner: owner.clone(),
                            name: name.clone(),
                            desc: desc.clone(),
                        });
                        bps.push(SurgicalBreakpoint {
                            class_name: class_dot.clone(),
                            method_name: method_name.clone(),
                            descriptor: descriptor.clone(),
                            bci,
                            role: BreakpointRole::WindowOpenAfter,
                            line: entry.code.line_for_bci(bci),
                            field_ref: Some(ref_str),
                        });
                    }
                }
            }
            op if is_array_load(op) => {
                let field_key = analysis
                    .array_ref_producers
                    .get(&bci)
                    .and_then(|prods| trace_producers_to_field(entry.cv, analysis, prods));
                let ref_str = field_key
                    .as_ref()
                    .map(|(o, n, d)| format!("{o}.{n}:{d}[]"))
                    .unwrap_or_else(|| "array_element".to_string());
                reads.insert(SharedReadTarget::ArrayElement { field_key });
                bps.push(SurgicalBreakpoint {
                    class_name: class_dot.clone(),
                    method_name: method_name.clone(),
                    descriptor: descriptor.clone(),
                    bci,
                    role: BreakpointRole::WindowOpenAfter,
                    line: entry.code.line_for_bci(bci),
                    field_ref: Some(ref_str),
                });
            }
            op if is_invoke(op) => {
                if let Some((owner, mname, desc)) = invoke_target(entry.cv, insn) {
                    if is_shared_collection_or_atomic_read(&owner, &mname) {
                        let recv_field = analysis
                            .call_arg_producers
                            .get(&bci)
                            .and_then(|args| args.first())
                            .and_then(|recv_prods| {
                                trace_producers_to_field(entry.cv, analysis, recv_prods)
                            });
                        let ref_str = format!("{owner}#{mname}{desc}");
                        reads.insert(SharedReadTarget::CollectionOrAtomic {
                            owner,
                            method: mname,
                            field_key: recv_field,
                        });
                        bps.push(SurgicalBreakpoint {
                            class_name: class_dot.clone(),
                            method_name: method_name.clone(),
                            descriptor: descriptor.clone(),
                            bci,
                            role: BreakpointRole::WindowOpenAfter,
                            line: entry.code.line_for_bci(bci),
                            field_ref: Some(ref_str),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    (
        visited_bcis.into_iter().collect(),
        hit_unmodified_param,
        tainted_params,
        reads,
        bps,
    )
}

pub fn slice_crash_trace(trace_text: &str, classes: &[ClassView<'_>]) -> Result<SliceResult> {
    slice_crash_trace_with_summary(trace_text, classes, None)
}

pub fn slice_crash_trace_with_summary(
    trace_text: &str,
    classes: &[ClassView<'_>],
    summary: Option<&super::cha_summary::ClasspathSummary>,
) -> Result<SliceResult> {
    const MAX_UNTYPED_ARRAY_MUTATORS: usize = 64;

    let (parsed_trace, frame_range) = parse_jvm_stack_trace_internal(trace_text);

    let ef_fields: BTreeSet<(String, String, String)> = summary
        .map(|s_info| {
            s_info
                .effectively_final_fields
                .iter()
                .map(|f| (f.owner.clone(), f.name.clone(), f.descriptor.clone()))
                .collect()
        })
        .unwrap_or_default();

    // First-entry-wins class_map (matching JVM classpath precedence).
    let mut class_map: HashMap<&str, &ClassView<'_>> = HashMap::new();
    let mut field_flags: HashMap<(String, String, String), u16> = HashMap::new();
    for cv in classes {
        let this_name = s(&cv.this_class);
        if let std::collections::hash_map::Entry::Vacant(e) = class_map.entry(this_name) {
            e.insert(cv);
            for f in &cv.fields {
                field_flags.insert(
                    (
                        this_name.to_string(),
                        s(&f.name).to_string(),
                        s(&f.descriptor).to_string(),
                    ),
                    f.access_flags,
                );
            }
        }
    }

    let resolved_entries = resolve_frames(&parsed_trace, frame_range, classes, &class_map)?;
    let resolved_frames: Vec<ResolvedFrame> =
        resolved_entries.iter().map(|e| e.frame.clone()).collect();

    let mut breakpoints: BTreeSet<SurgicalBreakpoint> = BTreeSet::new();
    let mut causal_read_targets: BTreeSet<SharedReadTarget> = BTreeSet::new();
    let mut causal_shared_reads: BTreeSet<String> = BTreeSet::new();
    let mut causal_mutators: BTreeSet<String> = BTreeSet::new();

    if let Some(crash_entry) = resolved_entries.first() {
        let seed_bci = crash_entry.frame.seed_bci;
        let seed_field_ref = crash_entry
            .analysis
            .bci_to_idx
            .get(&seed_bci)
            .and_then(|&idx| {
                let insn = &crash_entry.analysis.insns[idx];
                field_ref_target(crash_entry.cv, insn)
                    .map(|(o, n, d)| format!("{o}.{n}:{d}"))
                    .or_else(|| {
                        invoke_target(crash_entry.cv, insn).map(|(o, n, d)| format!("{o}#{n}{d}"))
                    })
            });

        breakpoints.insert(SurgicalBreakpoint {
            class_name: crash_entry.frame.class_name.clone(),
            method_name: crash_entry.frame.method_name.clone(),
            descriptor: crash_entry.frame.descriptor.clone(),
            bci: seed_bci,
            role: BreakpointRole::WindowCloseBefore,
            line: crash_entry.code.line_for_bci(seed_bci),
            field_ref: seed_field_ref,
        });

        let (_, mut need_caller, mut tainted_params, reads0, bps0) =
            backward_slice_entry_seeds(crash_entry, &[seed_bci], &field_flags, &ef_fields);
        causal_read_targets.extend(reads0);
        breakpoints.extend(bps0);

        if (need_caller || causal_read_targets.is_empty()) && resolved_entries.len() > 1 {
            for caller_entry in resolved_entries.iter().skip(1) {
                let caller_seed = caller_entry.frame.seed_bci;
                let caller_seeds =
                    caller_seeds_for_tainted_params(caller_entry, caller_seed, &tainted_params);
                let (_, hit_param, next_tainted, reads_c, bps_c) = backward_slice_entry_seeds(
                    caller_entry,
                    &caller_seeds,
                    &field_flags,
                    &ef_fields,
                );
                causal_read_targets.extend(reads_c);
                breakpoints.extend(bps_c);
                need_caller = hit_param;
                tainted_params = next_tainted;
                if !need_caller && !causal_read_targets.is_empty() {
                    break;
                }
            }
        }
    }

    for rt in &causal_read_targets {
        match rt {
            SharedReadTarget::Field { owner, name, desc } => {
                causal_shared_reads.insert(format!("{owner}.{name}:{desc}"));
            }
            SharedReadTarget::CollectionOrAtomic { owner, method, .. } => {
                causal_shared_reads.insert(format!("{owner}#{method}"));
            }
            SharedReadTarget::ArrayElement { field_key } => {
                if let Some((owner, name, desc)) = field_key {
                    causal_shared_reads.insert(format!("{owner}.{name}:{desc}[]"));
                } else {
                    causal_shared_reads.insert("array_element".to_string());
                }
            }
        }
    }

    // Whole-program mutator discovery across all winning classes (excluding <init> and <clinit>).
    if !causal_read_targets.is_empty() {
        let has_array_reads = causal_read_targets
            .iter()
            .any(|rt| matches!(rt, SharedReadTarget::ArrayElement { .. }));
        let mut untyped_array_mutators = 0usize;

        for cv in classes {
            if class_map
                .get(s(&cv.this_class))
                .map_or(false, |&winner| !std::ptr::eq(winner, cv))
            {
                continue;
            }
            let class_dot = s(&cv.this_class).replace('/', ".");
            for method in &cv.methods {
                let mname = s(&method.name);
                if mname == "<init>" || mname == "<clinit>" {
                    continue;
                }
                let Some(code) = method.code.as_ref() else {
                    continue;
                };
                let Ok(insns) = code.decode_instructions() else {
                    continue;
                };
                let mdesc = s(&method.descriptor);
                let mut method_analysis: Option<Option<MethodAnalysis>> = None;

                for insn in &insns {
                    match insn.opcode {
                        OP_PUTFIELD | OP_PUTSTATIC => {
                            if let Some((w_owner, w_name, w_desc)) = field_ref_target(cv, insn) {
                                if ef_fields.contains(&(
                                    w_owner.clone(),
                                    w_name.clone(),
                                    w_desc.clone(),
                                )) {
                                    continue;
                                }
                                let matches = causal_read_targets.iter().any(|rt| match rt {
                                    SharedReadTarget::Field { owner, name, desc } => {
                                        field_matches_target(
                                            &class_map, &w_owner, &w_name, &w_desc, owner, name,
                                            desc,
                                        )
                                    }
                                    SharedReadTarget::CollectionOrAtomic {
                                        field_key: Some((fo, fnm, fds)),
                                        ..
                                    } => w_name == *fnm && w_desc == *fds && w_owner == *fo,
                                    _ => false,
                                });
                                if matches {
                                    let field_ref = format!("{w_owner}.{w_name}:{w_desc}");
                                    causal_mutators.insert(format!(
                                        "{class_dot}#{mname}:{mdesc}@{}:{field_ref}",
                                        insn.bci
                                    ));
                                    breakpoints.insert(SurgicalBreakpoint {
                                        class_name: class_dot.clone(),
                                        method_name: mname.to_string(),
                                        descriptor: mdesc.to_string(),
                                        bci: insn.bci,
                                        role: BreakpointRole::ConflictWrite,
                                        line: code.line_for_bci(insn.bci),
                                        field_ref: Some(field_ref),
                                    });
                                }
                            }
                        }
                        op if is_array_store(op) && has_array_reads => {
                            let needs_field_trace = causal_read_targets.iter().any(|rt| {
                                matches!(
                                    rt,
                                    SharedReadTarget::ArrayElement {
                                        field_key: Some(_)
                                    }
                                )
                            });
                            let traced_field = if needs_field_trace {
                                method_analysis
                                    .get_or_insert_with(|| analyze_method(cv, method, code).ok())
                                    .as_ref()
                                    .and_then(|a| {
                                        a.array_ref_producers
                                            .get(&insn.bci)
                                            .and_then(|prods| trace_producers_to_field(cv, a, prods))
                                    })
                            } else {
                                None
                            };

                            let mut matched_ref: Option<String> = None;
                            let mut matched_untyped = false;
                            for rt in &causal_read_targets {
                                match rt {
                                    SharedReadTarget::ArrayElement {
                                        field_key: Some((fo, fnm, fds)),
                                    } => {
                                        if let Some((ref ao, ref anm, ref ads)) = traced_field {
                                            if field_matches_target(
                                                &class_map, ao, anm, ads, fo, fnm, fds,
                                            ) {
                                                matched_ref = Some(format!("{ao}.{anm}:{ads}[]"));
                                                break;
                                            }
                                        }
                                    }
                                    SharedReadTarget::ArrayElement { field_key: None } => {
                                        if untyped_array_mutators < MAX_UNTYPED_ARRAY_MUTATORS {
                                            matched_ref = Some("array_element".to_string());
                                            matched_untyped = true;
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }

                            if let Some(a_ref) = matched_ref {
                                if matched_untyped {
                                    untyped_array_mutators += 1;
                                }
                                causal_mutators.insert(format!(
                                    "{class_dot}#{mname}:{mdesc}@{}:{a_ref}",
                                    insn.bci
                                ));
                                breakpoints.insert(SurgicalBreakpoint {
                                    class_name: class_dot.clone(),
                                    method_name: mname.to_string(),
                                    descriptor: mdesc.to_string(),
                                    bci: insn.bci,
                                    role: BreakpointRole::ConflictWrite,
                                    line: code.line_for_bci(insn.bci),
                                    field_ref: Some(a_ref),
                                });
                            }
                        }
                        op if is_invoke(op) => {
                            if let Some((w_owner, w_mname, w_desc)) = invoke_target(cv, insn) {
                                if is_shared_collection_or_atomic_write(&w_owner, &w_mname) {
                                    let needs_recv_trace = causal_read_targets.iter().any(|rt| {
                                        matches!(
                                            rt,
                                            SharedReadTarget::CollectionOrAtomic {
                                                field_key: Some(_),
                                                ..
                                            } | SharedReadTarget::Field { .. }
                                        )
                                    });
                                    let recv_field = if needs_recv_trace {
                                        method_analysis
                                            .get_or_insert_with(|| {
                                                analyze_method(cv, method, code).ok()
                                            })
                                            .as_ref()
                                            .and_then(|a| {
                                                a.call_arg_producers
                                                    .get(&insn.bci)
                                                    .and_then(|args| args.first())
                                                    .and_then(|prods| {
                                                        trace_producers_to_field(cv, a, prods)
                                                    })
                                            })
                                    } else {
                                        None
                                    };

                                    let matches = causal_read_targets.iter().any(|rt| match rt {
                                        SharedReadTarget::CollectionOrAtomic {
                                            owner,
                                            field_key,
                                            ..
                                        } => {
                                            let owner_ok = w_owner == *owner
                                                || class_hierarchy_matches(
                                                    &class_map, &w_owner, owner,
                                                )
                                                || class_hierarchy_matches(
                                                    &class_map, owner, &w_owner,
                                                );
                                            if !owner_ok {
                                                return false;
                                            }
                                            match field_key {
                                                Some((fo, fnm, fds)) => recv_field
                                                    .as_ref()
                                                    .map_or(false, |(ro, rnm, rds)| {
                                                        field_matches_target(
                                                            &class_map, ro, rnm, rds, fo, fnm, fds,
                                                        )
                                                    }),
                                                None => true,
                                            }
                                        }
                                        SharedReadTarget::Field { owner, name, desc } => {
                                            let internal_field_type = desc
                                                .strip_prefix('L')
                                                .and_then(|d| d.strip_suffix(';'))
                                                .unwrap_or("");
                                            let type_ok = !internal_field_type.is_empty()
                                                && (internal_field_type == w_owner
                                                    || class_hierarchy_matches(
                                                        &class_map,
                                                        internal_field_type,
                                                        &w_owner,
                                                    ));
                                            type_ok
                                                && recv_field.as_ref().map_or(
                                                    false,
                                                    |(ro, rnm, rds)| {
                                                        field_matches_target(
                                                            &class_map, ro, rnm, rds, owner, name,
                                                            desc,
                                                        )
                                                    },
                                                )
                                        }
                                        SharedReadTarget::ArrayElement { .. } => false,
                                    });
                                    if matches {
                                        let m_ref = format!("{w_owner}#{w_mname}{w_desc}");
                                        causal_mutators.insert(format!(
                                            "{class_dot}#{mname}:{mdesc}@{}:{m_ref}",
                                            insn.bci
                                        ));
                                        breakpoints.insert(SurgicalBreakpoint {
                                            class_name: class_dot.clone(),
                                            method_name: mname.to_string(),
                                            descriptor: mdesc.to_string(),
                                            bci: insn.bci,
                                            role: BreakpointRole::ConflictWrite,
                                            line: code.line_for_bci(insn.bci),
                                            field_ref: Some(m_ref),
                                        });
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let bps_vec: Vec<SurgicalBreakpoint> = breakpoints.into_iter().collect();
    let reads_vec: Vec<String> = causal_shared_reads.into_iter().collect();
    let mutators_vec: Vec<String> = causal_mutators.into_iter().collect();

    let summary = format!(
        "Sliced {} trace frames ({} resolved) for {}: {} surgical breakpoints ({} shared reads, {} mutators)",
        parsed_trace.frames.len(),
        resolved_frames.len(),
        parsed_trace
            .exception_type
            .as_deref()
            .unwrap_or("unknown exception"),
        bps_vec.len(),
        reads_vec.len(),
        mutators_vec.len()
    );

    Ok(SliceResult {
        parsed_trace,
        resolved_frames,
        target_bci_set: TargetBciSet {
            breakpoints: bps_vec,
            causal_shared_reads: reads_vec,
            causal_mutators: mutators_vec,
        },
        summary,
    })
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::parser::parse_class;
    use tempfile::NamedTempFile;

    const OP_ILOAD_1: u8 = 0x1B;
    const OP_ALOAD_1: u8 = 0x2B;
    const OP_ALOAD_2: u8 = 0x2C;
    const OP_ASTORE_1: u8 = 0x4C;
    const OP_ASTORE_2: u8 = 0x4D;

    /// Minimal JVMS .class binary builder for unit tests (avoids guessing external builder APIs).
    struct MiniClassBuilder {
        this_class: String,
        super_class: String,
        cp: Vec<CpItem>,
        fields: Vec<(u16, String, String)>,
        methods: Vec<MiniMethod>,
    }

    #[derive(Clone, Eq, PartialEq)]
    enum CpItem {
        Utf8(String),
        Class(u16),
        NameAndType(u16, u16),
        Fieldref(u16, u16),
        Methodref(u16, u16),
        InterfaceMethodref(u16, u16),
    }

    struct MiniMethod {
        access_flags: u16,
        name: String,
        descriptor: String,
        max_stack: u16,
        max_locals: u16,
        code: Vec<u8>,
        line_numbers: Vec<(u16, u16)>,
    }

    impl MiniClassBuilder {
        fn new(this_class: &str, super_class: &str) -> Self {
            Self {
                this_class: this_class.to_string(),
                super_class: super_class.to_string(),
                cp: Vec::new(),
                fields: Vec::new(),
                methods: Vec::new(),
            }
        }

        fn add_cp(&mut self, item: CpItem) -> u16 {
            if let Some(pos) = self.cp.iter().position(|e| e == &item) {
                return (pos + 1) as u16;
            }
            self.cp.push(item);
            self.cp.len() as u16
        }

        fn utf8(&mut self, s: &str) -> u16 {
            self.add_cp(CpItem::Utf8(s.to_string()))
        }

        fn class(&mut self, name: &str) -> u16 {
            let u = self.utf8(name);
            self.add_cp(CpItem::Class(u))
        }

        fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let c = self.class(owner);
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::Fieldref(c, nt))
        }

        fn methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let c = self.class(owner);
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::Methodref(c, nt))
        }

        fn iface_methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let c = self.class(owner);
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::InterfaceMethodref(c, nt))
        }

        fn add_field(&mut self, flags: u16, name: &str, desc: &str) {
            self.fields
                .push((flags, name.to_string(), desc.to_string()));
        }

        fn add_method(
            &mut self,
            access_flags: u16,
            name: &str,
            descriptor: &str,
            max_stack: u16,
            max_locals: u16,
            code: Vec<u8>,
            line_numbers: Vec<(u16, u16)>,
        ) {
            self.methods.push(MiniMethod {
                access_flags,
                name: name.to_string(),
                descriptor: descriptor.to_string(),
                max_stack,
                max_locals,
                code,
                line_numbers,
            });
        }

        fn build(mut self) -> Vec<u8> {
            let this_idx = self.class(&self.this_class.clone());
            let super_idx = self.class(&self.super_class.clone());
            let code_attr_name = self.utf8("Code");
            let lnt_attr_name = self.utf8("LineNumberTable");

            let mut field_cp_indices = Vec::new();
            for (_, name, desc) in self.fields.clone() {
                field_cp_indices.push((self.utf8(&name), self.utf8(&desc)));
            }
            let method_names: Vec<(String, String)> = self
                .methods
                .iter()
                .map(|m| (m.name.clone(), m.descriptor.clone()))
                .collect();
            let mut method_cp_indices = Vec::new();
            for (n, d) in method_names {
                let n_idx = self.utf8(&n);
                let d_idx = self.utf8(&d);
                method_cp_indices.push((n_idx, d_idx));
            }

            let mut out = Vec::new();
            out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&61u16.to_be_bytes());
            out.extend_from_slice(&((self.cp.len() + 1) as u16).to_be_bytes());

            for item in &self.cp {
                match item {
                    CpItem::Utf8(s) => {
                        out.push(1);
                        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                        out.extend_from_slice(s.as_bytes());
                    }
                    CpItem::Class(name_idx) => {
                        out.push(7);
                        out.extend_from_slice(&name_idx.to_be_bytes());
                    }
                    CpItem::Fieldref(c, nt) => {
                        out.push(9);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nt.to_be_bytes());
                    }
                    CpItem::Methodref(c, nt) => {
                        out.push(10);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nt.to_be_bytes());
                    }
                    CpItem::InterfaceMethodref(c, nt) => {
                        out.push(11);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nt.to_be_bytes());
                    }
                    CpItem::NameAndType(n, d) => {
                        out.push(12);
                        out.extend_from_slice(&n.to_be_bytes());
                        out.extend_from_slice(&d.to_be_bytes());
                    }
                }
            }

            out.extend_from_slice(&0x0021u16.to_be_bytes()); // public super
            out.extend_from_slice(&this_idx.to_be_bytes());
            out.extend_from_slice(&super_idx.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // interfaces

            out.extend_from_slice(&(self.fields.len() as u16).to_be_bytes());
            for (i, (flags, _, _)) in self.fields.iter().enumerate() {
                let (n_idx, d_idx) = field_cp_indices[i];
                out.extend_from_slice(&flags.to_be_bytes());
                out.extend_from_slice(&n_idx.to_be_bytes());
                out.extend_from_slice(&d_idx.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
            }

            out.extend_from_slice(&(self.methods.len() as u16).to_be_bytes());
            for (i, m) in self.methods.iter().enumerate() {
                let (n_idx, d_idx) = method_cp_indices[i];
                out.extend_from_slice(&m.access_flags.to_be_bytes());
                out.extend_from_slice(&n_idx.to_be_bytes());
                out.extend_from_slice(&d_idx.to_be_bytes());
                out.extend_from_slice(&1u16.to_be_bytes()); // Code attr

                let has_lnt = !m.line_numbers.is_empty();
                let lnt_attr_len = 2 + m.line_numbers.len() * 4;
                let code_attr_len = 2
                    + 2
                    + 4
                    + m.code.len()
                    + 2
                    + 2
                    + if has_lnt { 6 + lnt_attr_len } else { 0 };

                out.extend_from_slice(&code_attr_name.to_be_bytes());
                out.extend_from_slice(&(code_attr_len as u32).to_be_bytes());
                out.extend_from_slice(&m.max_stack.to_be_bytes());
                out.extend_from_slice(&m.max_locals.to_be_bytes());
                out.extend_from_slice(&(m.code.len() as u32).to_be_bytes());
                out.extend_from_slice(&m.code);
                out.extend_from_slice(&0u16.to_be_bytes()); // exception_table_length
                out.extend_from_slice(&(u16::from(has_lnt)).to_be_bytes());
                if has_lnt {
                    out.extend_from_slice(&lnt_attr_name.to_be_bytes());
                    out.extend_from_slice(&(lnt_attr_len as u32).to_be_bytes());
                    out.extend_from_slice(&(m.line_numbers.len() as u16).to_be_bytes());
                    for &(pc, line) in &m.line_numbers {
                        out.extend_from_slice(&pc.to_be_bytes());
                        out.extend_from_slice(&line.to_be_bytes());
                    }
                }
            }

            out.extend_from_slice(&0u16.to_be_bytes()); // class attrs
            out
        }
    }

    fn u16_be(v: u16) -> [u8; 2] {
        v.to_be_bytes()
    }

    #[test]
    fn parses_jep358_npe_variants() {
        let t1 = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.cached" is null
	at com.example.Cache.getLength(Cache.java:42)
	at com.example.Cache.lambda$run$0(Cache.java:19)"#;
        let p1 = parse_jvm_stack_trace(t1);
        assert_eq!(p1.exception_type.as_deref(), Some("java.lang.NullPointerException"));
        let hint = p1.npe_hint.unwrap();
        assert_eq!(hint.operation, "invoke");
        assert_eq!(hint.field_or_method.as_deref(), Some("java.lang.String.length()"));
        assert_eq!(hint.receiver_expr.as_deref(), Some("this.cached"));
        assert_eq!(p1.frames.len(), 2);
        assert!(!p1.frames[0].is_lambda);
        assert!(p1.frames[1].is_lambda);
        assert_eq!(p1.frames[0].internal_class_name, "com/example/Cache");

        let t2 = r#"java.lang.NullPointerException: Cannot read field "value" because "node" is null
	at com.example.List.read(List.java:10)"#;
        assert_eq!(
            parse_jvm_stack_trace(t2).npe_hint.unwrap().operation,
            "read_field"
        );

        let t3 = r#"java.lang.NullPointerException: Cannot assign field "next" because "tail" is null
	at com.example.List.append(List.java:20)"#;
        assert_eq!(
            parse_jvm_stack_trace(t3).npe_hint.unwrap().operation,
            "assign_field"
        );

        let t4 = r#"java.lang.NullPointerException: Cannot load from object array because "items" is null
	at com.example.Arr.get(Arr.java:7)"#;
        assert_eq!(
            parse_jvm_stack_trace(t4).npe_hint.unwrap().operation,
            "array_load"
        );

        let t5 = r#"java.lang.NullPointerException: Cannot read the array length because "buf" is null
	at com.example.Arr.len(Arr.java:11)"#;
        assert_eq!(
            parse_jvm_stack_trace(t5).npe_hint.unwrap().operation,
            "array_length"
        );
    }

    #[test]
    fn parses_caused_by_and_assertions() {
        let trace = r#"java.lang.RuntimeException: outer failure
	at com.example.App.main(App.java:15)
Caused by: org.opentest4j.AssertionFailedError: expected: <10> but was: <7>
	at java.base/com.example.Worker.<init>(Worker.java:33)
	at com.example.App.run(App.java:22)"#;

        let parsed = parse_jvm_stack_trace(trace);
        assert_eq!(
            parsed.exception_type.as_deref(),
            Some("org.opentest4j.AssertionFailedError")
        );
        assert_eq!(parsed.assertion_actual.as_deref(), Some("7"));
        assert_eq!(parsed.frames.len(), 3);
        assert_eq!(parsed.frames[1].class_name, "com.example.Worker");
        assert_eq!(parsed.frames[1].method_name, "<init>");
        assert_eq!(parsed.frames[1].line_number, Some(33));

        let junit4 = "junit.framework.ComparisonFailure: expected:<abc> but was:<xyz>\n\tat T.test(T.java:5)";
        assert_eq!(
            parse_jvm_stack_trace(junit4).assertion_actual.as_deref(),
            Some("xyz")
        );

        let assertj = "java.lang.AssertionError: Expecting actual:\n  <42>\nto be equal to:\n  <99>\n\tat T.test(T.java:9)";
        assert_eq!(
            parse_jvm_stack_trace(assertj).assertion_actual.as_deref(),
            Some("42")
        );
    }

    #[test]
    fn target_bci_set_roundtrips_json_and_file() {
        let set = TargetBciSet {
            breakpoints: vec![SurgicalBreakpoint {
                class_name: "com.example.Foo".to_string(),
                method_name: "bar".to_string(),
                descriptor: "()V".to_string(),
                bci: 4,
                role: BreakpointRole::WindowOpenAfter,
                line: Some(12),
                field_ref: Some("com/example/Foo.val:Ljava/lang/String;".to_string()),
            }],
            causal_shared_reads: vec!["com/example/Foo.val:Ljava/lang/String;".to_string()],
            causal_mutators: vec!["com.example.Foo#clear:()V@1:com/example/Foo.val:Ljava/lang/String;".to_string()],
        };
        let sites = set.to_conflict_sites();
        assert_eq!(
            sites,
            vec!["com/example/Foo#bar#()V@4:WINDOW_OPEN_AFTER".to_string()]
        );

        let json = serde_json::to_string(&set).unwrap();
        assert_eq!(TargetBciSet::from_path_or_json(&json).unwrap(), set);

        let tmp = NamedTempFile::new().unwrap();
        fs::write(tmp.path(), &json).unwrap();
        assert_eq!(
            TargetBciSet::from_path_or_json(tmp.path().to_str().unwrap()).unwrap(),
            set
        );
    }

    /// Verbatim `slice-crash --output-bci-set` output from the PREEMPT seedflake corpus;
    /// the agent-side `SurgicalTargetSpecParseTest` parses the same text and pins the same
    /// canonical wire string.
    const SLICE_CRASH_OUTPUT: &str = r#"{
  "breakpoints": [
    {
      "className": "seed.bad.JsonLike",
      "methodName": "reflect",
      "descriptor": "(Ljava/lang/Object;)Ljava/lang/String;",
      "bci": 78,
      "role": "WINDOW_CLOSE_BEFORE",
      "line": 11,
      "fieldRef": null
    }
  ],
  "causalSharedReads": [],
  "causalMutators": []
}"#;
    const CANONICAL_WIRE: &str = r#"[{"className":"seed/bad/JsonLike","methodName":"reflect","descriptor":"(Ljava/lang/Object;)Ljava/lang/String;","bci":78,"role":"WINDOW_CLOSE_BEFORE"}]"#;

    #[test]
    fn slicer_target_bci_canonical_wire_is_exact_and_input_form_independent() {
        let from_inline_object = TargetBciSet::from_path_or_json(SLICE_CRASH_OUTPUT).unwrap();
        assert_eq!(from_inline_object.to_canonical_wire(), CANONICAL_WIRE);
        assert_eq!(
            from_inline_object.to_conflict_sites(),
            vec!["seed/bad/JsonLike#reflect#(Ljava/lang/Object;)Ljava/lang/String;@78:WINDOW_CLOSE_BEFORE"]
        );

        let tmp = NamedTempFile::new().unwrap();
        fs::write(tmp.path(), SLICE_CRASH_OUTPUT).unwrap();
        let spellings = [
            tmp.path().to_str().unwrap().to_string(),
            CANONICAL_WIRE.to_string(),
            r#"[{"class":"seed/bad/JsonLike","method":"reflect","desc":"(Ljava/lang/Object;)Ljava/lang/String;","bci":"78","role":1}]"#.to_string(),
            "seed.bad.JsonLike#reflect#(Ljava/lang/Object;)Ljava/lang/String;@78:WINDOW_CLOSE_BEFORE".to_string(),
            " seed.bad.JsonLike#reflect:(Ljava/lang/Object;)Ljava/lang/String;@78:window-close-before, ".to_string(),
        ];
        for spec in &spellings {
            let set = TargetBciSet::from_path_or_json(spec).unwrap();
            assert_eq!(set.to_canonical_wire(), CANONICAL_WIRE, "spec: {spec}");
            assert_eq!(
                set.to_conflict_sites(),
                from_inline_object.to_conflict_sites(),
                "spec: {spec}"
            );
        }

        // Every role the Rust side can emit round-trips through `parse`.
        for role in BreakpointRole::ALL {
            assert_eq!(BreakpointRole::parse(role.as_upper_str()), Some(role));
        }
    }

    #[test]
    fn slicer_target_bci_rejects_invalid_specs_naming_the_token() {
        let cases: &[(&str, &str)] = &[
            ("a.B#m#()V@3:WINDOW_SIDEWAYS", "WINDOW_SIDEWAYS"),
            ("a.B#m@3:CONFLICT_WRITE", "descriptor"),
            ("a.B#m#()V@x:CONFLICT_WRITE", "bci"),
            (r#"{"causalMutators":[]}"#, "breakpoints"),
            (r#"{"breakpoints":[]}"#, "no breakpoints"),
            ("/definitely/missing/target-bci.json", "neither a readable file"),
            ("", "empty"),
        ];
        for (spec, needle) in cases {
            let err = format!("{:#}", TargetBciSet::from_path_or_json(spec).unwrap_err());
            assert!(err.contains(needle), "spec `{spec}`: {err}");
        }
    }

    #[test]
    fn slices_npe_back_to_field_read_and_finds_mutators() {
        let mut b = MiniClassBuilder::new("com/example/SharedBox", "java/lang/Object");
        b.add_field(0x0002, "cached", "Ljava/lang/String;");
        let f_cached = b.fieldref("com/example/SharedBox", "cached", "Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");
        let m_obj_init = b.methodref("java/lang/Object", "<init>", "()V");

        // <init>: must NOT be emitted as ConflictWrite!
        let mut init_code = vec![OP_ALOAD_0, OP_INVOKESPECIAL];
        init_code.extend_from_slice(&u16_be(m_obj_init));
        init_code.extend_from_slice(&[OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD]);
        init_code.extend_from_slice(&u16_be(f_cached));
        init_code.push(OP_RETURN);
        b.add_method(0x0001, "<init>", "()V", 2, 1, init_code, vec![(0, 5)]);

        // getLen(): 0: aload_0; 1: getfield cached; 4: astore_1; 5: aload_1; 6: invokevirtual length; 9: ireturn
        let mut get_code = vec![OP_ALOAD_0, OP_GETFIELD];
        get_code.extend_from_slice(&u16_be(f_cached));
        get_code.extend_from_slice(&[OP_ASTORE_1, OP_ALOAD_1, OP_INVOKEVIRTUAL]);
        get_code.extend_from_slice(&u16_be(m_len));
        get_code.push(OP_IRETURN);
        b.add_method(
            0x0001,
            "getLen",
            "()I",
            2,
            2,
            get_code,
            vec![(0, 10), (5, 11)],
        );

        // clear(): 0: aload_0; 1: aconst_null; 2: putfield cached; 5: return
        let mut clear_code = vec![OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD];
        clear_code.extend_from_slice(&u16_be(f_cached));
        clear_code.push(OP_RETURN);
        b.add_method(0x0001, "clear", "()V", 2, 1, clear_code, vec![(0, 20)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();

        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "s" is null
	at com.example.SharedBox.getLen(SharedBox.java:11)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert_eq!(res.resolved_frames.len(), 1);
        assert_eq!(res.resolved_frames[0].seed_bci, 6);

        let bps = &res.target_bci_set.breakpoints;
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "getLen"
                && bp.bci == 1
        }));
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::WindowCloseBefore
                && bp.method_name == "getLen"
                && bp.bci == 6
        }));
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite
                && bp.method_name == "clear"
                && bp.bci == 2
        }));
        assert!(!bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.method_name == "<init>"
        }));
    }

    #[test]
    fn disambiguates_overloads_via_caller_call_chain() {
        let mut b = MiniClassBuilder::new("com/example/Overload", "java/lang/Object");
        b.add_field(0x0002, "txt", "Ljava/lang/String;");
        let f_txt = b.fieldref("com/example/Overload", "txt", "Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");
        let m_work_str = b.methodref("com/example/Overload", "work", "(Ljava/lang/String;)I");

        // Overload 1: work(I)I at line 30 (no line 15!)
        b.add_method(
            0x0001,
            "work",
            "(I)I",
            1,
            2,
            vec![OP_ILOAD_1, OP_IRETURN],
            vec![(0, 30)],
        );

        // Overload 2: work(Ljava/lang/String;)I at line 40
        let mut w_str = vec![OP_ALOAD_1, OP_INVOKEVIRTUAL];
        w_str.extend_from_slice(&u16_be(m_len));
        w_str.push(OP_IRETURN);
        b.add_method(
            0x0001,
            "work",
            "(Ljava/lang/String;)I",
            1,
            2,
            w_str,
            vec![(0, 40)],
        );

        // Caller entry(): loads this.txt and calls work(String) at line 50
        let mut entry_code = vec![OP_ALOAD_0, OP_ALOAD_0, OP_GETFIELD];
        entry_code.extend_from_slice(&u16_be(f_txt));
        entry_code.push(OP_INVOKEVIRTUAL);
        entry_code.extend_from_slice(&u16_be(m_work_str));
        entry_code.push(OP_IRETURN);
        b.add_method(
            0x0001,
            "entry",
            "()I",
            2,
            1,
            entry_code,
            vec![(0, 50)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();

        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "s" is null
	at com.example.Overload.work(Overload.java:40)
	at com.example.Overload.entry(Overload.java:50)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert_eq!(res.resolved_frames[0].descriptor, "(Ljava/lang/String;)I");
        assert_eq!(
            res.resolved_frames[0].disambiguated_by,
            "call_chain_and_line_number"
        );
        // Since work(String) dereferences param 1, backward slice continues into entry() and finds GETFIELD txt!
        assert!(res
            .target_bci_set
            .breakpoints
            .iter()
            .any(|bp| bp.role == BreakpointRole::WindowOpenAfter && bp.method_name == "entry"));
    }

    #[test]
    fn slices_through_cdg_control_dependence_and_map_read() {
        let mut b = MiniClassBuilder::new("com/example/MapFlag", "java/lang/Object");
        b.add_field(0x0002, "flag", "Z");
        b.add_field(0x0002, "map", "Ljava/util/Map;");
        let f_flag = b.fieldref("com/example/MapFlag", "flag", "Z");
        let f_map = b.fieldref("com/example/MapFlag", "map", "Ljava/util/Map;");
        let m_map_get = b.iface_methodref(
            "java/util/Map",
            "get",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let m_map_put = b.iface_methodref(
            "java/util/Map",
            "put",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let m_to_str = b.methodref("java/lang/Object", "toString", "()Ljava/lang/String;");

        // check(Object key):
        // 0: aload_0
        // 1: getfield flag
        // 4: ifeq +7 (bci 11)
        // 7: aconst_null
        // 8: astore_2
        // 9: goto +12 (bci 21)
        // 12: aload_0 -> wait: 4+7=11, let's compute exact byte offsets:
        //   0: aload_0 (1)
        //   1: getfield (3) -> bci 4
        //   4: ifeq (3) -> offset +8 => 12
        //   7: aconst_null (1)
        //   8: astore_2 (1)
        //   9: goto (3) -> offset +11 => 20
        //   12: aload_0 (1)
        //   13: getfield map (3)
        //   16: aload_1 (1)
        //   17: invokeinterface Map.get (5) -> bci 22
        //   22: astore_2 (1) -> bci 23
        //   23: aload_2 (1)
        //   24: invokevirtual toString (3)
        //   27: pop (1)
        //   28: return (1)
        //Wait: 9 + 11 = 20, not 23! 23 - 9 = 14! Let's compute exact offsets:
        // 0: aload_0 (1)
        // 1: getfield (3)
        // 4: ifeq +8 -> 12 (3)
        // 7: aconst_null (1)
        // 8: astore_2 (1)
        // 9: goto +14 -> 23 (3)
        // 12: aload_0 (1)
        // 13: getfield map (3)
        // 16: aload_1 (1)
        // 17: invokeinterface Map.get (5 bytes: 0xB9 idx1 idx2 count 0) -> next bci 22
        // 22: astore_2 (1) -> next bci 23
        // 23: aload_2 (1)
        // 24: invokevirtual toString (3)
        // 27: pop (1)
        // 28: return (1)
        let mut check_code = vec![OP_ALOAD_0, OP_GETFIELD];
        check_code.extend_from_slice(&u16_be(f_flag));
        check_code.push(OP_IFEQ);
        check_code.extend_from_slice(&8i16.to_be_bytes());
        check_code.extend_from_slice(&[OP_ACONST_NULL, OP_ASTORE_2, OP_GOTO]);
        check_code.extend_from_slice(&14i16.to_be_bytes());
        check_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        check_code.extend_from_slice(&u16_be(f_map));
        check_code.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        check_code.extend_from_slice(&u16_be(m_map_get));
        check_code.extend_from_slice(&[2, 0]); // count=2, 0
        check_code.extend_from_slice(&[OP_ASTORE_2, OP_ALOAD_2, OP_INVOKEVIRTUAL]);
        check_code.extend_from_slice(&u16_be(m_to_str));
        check_code.extend_from_slice(&[OP_POP, OP_RETURN]);

        b.add_method(
            0x0001,
            "check",
            "(Ljava/lang/Object;)V",
            3,
            3,
            check_code,
            vec![(0, 10), (12, 13), (23, 15)],
        );

        // update(Object k, Object v): calls map.put(k, v)
        let mut upd_code = vec![OP_ALOAD_0, OP_GETFIELD];
        upd_code.extend_from_slice(&u16_be(f_map));
        upd_code.extend_from_slice(&[OP_ALOAD_1, OP_ALOAD_2, OP_INVOKEINTERFACE]);
        upd_code.extend_from_slice(&u16_be(m_map_put));
        upd_code.extend_from_slice(&[3, 0, OP_POP, OP_RETURN]);
        b.add_method(
            0x0001,
            "update",
            "(Ljava/lang/Object;Ljava/lang/Object;)V",
            3,
            3,
            upd_code,
            vec![(0, 30)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "Object.toString()" because "val" is null
	at com.example.MapFlag.check(MapFlag.java:15)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        let bps = &res.target_bci_set.breakpoints;
        // CDG backward slice reaches BOTH getfield flag (bci 1) AND map.get (bci 17) AND getfield map (bci 13)!
        assert!(bps.iter().any(|bp| bp.role == BreakpointRole::WindowOpenAfter && bp.bci == 1));
        assert!(bps.iter().any(|bp| bp.role == BreakpointRole::WindowOpenAfter && bp.bci == 17));
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.method_name == "update"
        }));
    }

    #[test]
    fn slicer_invokedynamic_uses_callsite_descriptor_for_stack_balance() {
        use super::super::parser::test_builder::ClassBuilder;
        use super::super::parser::{LineNumberEntry, ACC_PUBLIC};

        let mut cb = ClassBuilder::new("com/example/IndyTest");
        cb.add_field(0x0002, "sharedStr", "Ljava/lang/String;");
        let f_shared = cb.add_fieldref("com/example/IndyTest", "sharedStr", "Ljava/lang/String;");
        let m_len = cb.add_methodref("java/lang/String", "length", "()I");
        let m_tostr = cb.add_methodref("java/lang/Object", "toString", "()Ljava/lang/String;");

        // StringConcatFactory indy: callsite takes (String, int) -> String (resolve_invokedynamic_target is None).
        let m_scf = cb.add_methodref(
            "java/lang/invoke/StringConcatFactory",
            "makeConcatWithConstants",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;",
        );
        let mh_scf = cb.add_method_handle(6, m_scf);
        let tmpl = cb.add_string("\x01-\x01");
        let bsm_scf = cb.add_bootstrap_method(mh_scf, vec![tmpl]);
        let indy_scf = cb.add_invoke_dynamic(
            bsm_scf,
            "makeConcatWithConstants",
            "(Ljava/lang/String;I)Ljava/lang/String;",
        );

        // LambdaMetafactory indy: callsite takes 1 captured String and returns Runnable,
        // while impl_descriptor takes (String, int) -> V (2 params, void return).
        let m_lmf = cb.add_methodref(
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let mh_lmf = cb.add_method_handle(6, m_lmf);
        let sam_mt = cb.add_method_type("()V");
        let m_impl = cb.add_methodref("com/example/IndyTest", "lambda$body", "(Ljava/lang/String;I)V");
        let mh_impl = cb.add_method_handle(6, m_impl);
        let bsm_lmf = cb.add_bootstrap_method(mh_lmf, vec![sam_mt, mh_impl, sam_mt]);
        let indy_lmf = cb.add_invoke_dynamic(
            bsm_lmf,
            "run",
            "(Ljava/lang/String;)Ljava/lang/Runnable;",
        );

        let mut run_code = vec![OP_ALOAD_0, OP_GETFIELD];
        run_code.extend_from_slice(&u16_be(f_shared));
        run_code.push(OP_ILOAD_1);
        run_code.push(OP_INVOKEDYNAMIC);
        run_code.extend_from_slice(&u16_be(indy_scf));
        run_code.extend_from_slice(&[0, 0, OP_ASTORE_2, OP_ALOAD_2, OP_INVOKEVIRTUAL]);
        run_code.extend_from_slice(&u16_be(m_len));
        run_code.push(OP_IRETURN);
        cb.add_method_full(
            ACC_PUBLIC,
            "run",
            "(I)I",
            4,
            3,
            Some(run_code),
            Vec::new(),
            vec![
                LineNumberEntry { start_pc: 0, line_number: 10 },
                LineNumberEntry { start_pc: 11, line_number: 11 },
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let mut lmf_code = vec![OP_ALOAD_0, OP_GETFIELD];
        lmf_code.extend_from_slice(&u16_be(f_shared));
        lmf_code.push(OP_INVOKEDYNAMIC);
        lmf_code.extend_from_slice(&u16_be(indy_lmf));
        lmf_code.extend_from_slice(&[0, 0, OP_INVOKEVIRTUAL]);
        lmf_code.extend_from_slice(&u16_be(m_tostr));
        lmf_code.push(0xB0); // areturn
        cb.add_method_full(
            ACC_PUBLIC,
            "makeLambda",
            "()Ljava/lang/String;",
            4,
            2,
            Some(lmf_code),
            Vec::new(),
            vec![LineNumberEntry { start_pc: 0, line_number: 20 }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let bytes = cb.build();
        let cv = parse_class(&bytes).unwrap();

        let lmf_method = cv.methods.iter().find(|m| m.name == "makeLambda").unwrap();
        let analysis = analyze_method(&cv, lmf_method, lmf_method.code.as_ref().unwrap()).unwrap();
        assert_eq!(analysis.call_arg_producers.get(&4).map(Vec::len), Some(1));
        assert!(analysis.call_arg_producers[&4][0].contains(&1));
        let idx_tostr = analysis.bci_to_idx[&9];
        assert!(analysis.data_deps[idx_tostr].contains(&4));

        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "s" is null
	at com.example.IndyTest.run(IndyTest.java:11)"#;
        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "run"
                && bp.bci == 1
                && bp.field_ref.as_deref() == Some("com/example/IndyTest.sharedStr:Ljava/lang/String;")
        }));
    }

    #[test]
    fn slicer_dup2_x2_form3_preserves_stack_depth_and_provenance() {
        let b = MiniClassBuilder::new("com/example/DupTest", "java/lang/Object");
        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();

        // Form 3: ..., v3(cat2@10), v2(cat1@20), v1(cat1@30) -> ..., v2(20), v1(30), v3(10), v2(20), v1(30)
        let mut state = DataflowState {
            stack: vec![
                StackVal::from_bci(10, true),
                StackVal::from_bci(20, false),
                StackVal::from_bci(30, false),
            ],
            ..Default::default()
        };
        let dup_insn = Instruction {
            bci: 50,
            opcode: OP_DUP2_X2,
            len: 1,
            wide: false,
            operand: Operand::None,
        };
        let mut deps = BTreeSet::new();
        let mut unmod = false;
        let mut call_args = None;
        let mut arr_ref = None;
        step_instruction(
            &dup_insn,
            &cv,
            &mut state,
            1,
            MIN_SIMULATED_STACK_CAP,
            &mut deps,
            &mut unmod,
            &mut call_args,
            &mut arr_ref,
        );

        assert_eq!(state.stack.len(), 5);
        let prods: Vec<Vec<u32>> = state
            .stack
            .iter()
            .map(|v| v.producers.iter().copied().collect())
            .collect();
        assert_eq!(prods, vec![vec![20], vec![30], vec![10], vec![20], vec![30]]);
        let cat2s: Vec<bool> = state.stack.iter().map(|v| v.is_cat2).collect();
        assert_eq!(cat2s, vec![false, false, true, false, false]);

        // Verify LNEG (0x75) and LSHL (0x79) preserve wide category-2 result.
        let mut lneg_state = DataflowState {
            stack: vec![StackVal::from_bci(1, true)],
            ..Default::default()
        };
        let mut lneg_deps = BTreeSet::new();
        step_instruction(
            &Instruction {
                bci: 2,
                opcode: OP_LNEG,
                len: 1,
                wide: false,
                operand: Operand::None,
            },
            &cv,
            &mut lneg_state,
            1,
            MIN_SIMULATED_STACK_CAP,
            &mut lneg_deps,
            &mut unmod,
            &mut call_args,
            &mut arr_ref,
        );
        assert_eq!(lneg_state.stack.len(), 1);
        assert!(lneg_state.stack[0].is_cat2);
        assert!(lneg_deps.contains(&1));

        let mut lshl_state = DataflowState {
            stack: vec![StackVal::from_bci(1, true), StackVal::from_bci(2, false)],
            ..Default::default()
        };
        let mut lshl_deps = BTreeSet::new();
        step_instruction(
            &Instruction {
                bci: 3,
                opcode: 0x79, // OP_LSHL
                len: 1,
                wide: false,
                operand: Operand::None,
            },
            &cv,
            &mut lshl_state,
            1,
            MIN_SIMULATED_STACK_CAP,
            &mut lshl_deps,
            &mut unmod,
            &mut call_args,
            &mut arr_ref,
        );
        assert_eq!(lshl_state.stack.len(), 1);
        assert!(lshl_state.stack[0].is_cat2);
        assert_eq!(lshl_deps, BTreeSet::from([1, 2]));
    }

    #[test]
    fn slicer_recognizes_varhandle_reads_and_writes() {
        let mut b = MiniClassBuilder::new("com/example/VhBox", "java/lang/Object");
        b.add_field(0x0018, "VH", "Ljava/lang/invoke/VarHandle;");
        let f_vh = b.fieldref("com/example/VhBox", "VH", "Ljava/lang/invoke/VarHandle;");
        let m_vh_get = b.methodref(
            "java/lang/invoke/VarHandle",
            "getVolatile",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let m_vh_set = b.methodref(
            "java/lang/invoke/VarHandle",
            "setVolatile",
            "(Ljava/lang/Object;Ljava/lang/Object;)V",
        );
        let m_tostr = b.methodref("java/lang/Object", "toString", "()Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");

        let mut read_code = vec![OP_GETSTATIC];
        read_code.extend_from_slice(&u16_be(f_vh));
        read_code.extend_from_slice(&[OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        read_code.extend_from_slice(&u16_be(m_vh_get));
        read_code.extend_from_slice(&[OP_ASTORE_1, OP_ALOAD_1, OP_INVOKEVIRTUAL]);
        read_code.extend_from_slice(&u16_be(m_tostr));
        read_code.push(OP_INVOKEVIRTUAL);
        read_code.extend_from_slice(&u16_be(m_len));
        read_code.push(OP_IRETURN);
        b.add_method(0x0001, "readLen", "()I", 3, 2, read_code, vec![(0, 10), (8, 11)]);

        let mut write_code = vec![OP_GETSTATIC];
        write_code.extend_from_slice(&u16_be(f_vh));
        write_code.extend_from_slice(&[OP_ALOAD_0, OP_ALOAD_1, OP_INVOKEVIRTUAL]);
        write_code.extend_from_slice(&u16_be(m_vh_set));
        write_code.push(OP_RETURN);
        b.add_method(
            0x0001,
            "writeVal",
            "(Ljava/lang/Object;)V",
            3,
            2,
            write_code,
            vec![(0, 20)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.Object.toString()" because "v" is null
	at com.example.VhBox.readLen(VhBox.java:11)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "java/lang/invoke/VarHandle#getVolatile"));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "readLen"
                && bp.bci == 4
        }));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite
                && bp.method_name == "writeVal"
                && bp.bci == 5
        }));
    }

    #[test]
    fn slice_crash_trace_with_summary_skips_effectively_final_field() {
        use super::super::cha_summary::{
            ClasspathSummary, EffectivelyFinalField, EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED,
        };

        let mut b = MiniClassBuilder::new("com/example/EfBox", "java/lang/Object");
        b.add_field(0x0002, "efVal", "Ljava/lang/String;");
        b.add_field(0x0002, "mutVal", "Ljava/lang/String;");
        let f_ef = b.fieldref("com/example/EfBox", "efVal", "Ljava/lang/String;");
        let f_mut = b.fieldref("com/example/EfBox", "mutVal", "Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");

        // 0: aload_0; 1: getfield efVal; 4: ifnull +11 (->15);
        // 7: aload_0; 8: getfield mutVal; 11: invokevirtual length; 14: ireturn;
        // 15: iconst_0; 16: ireturn
        let mut read_code = vec![OP_ALOAD_0, OP_GETFIELD];
        read_code.extend_from_slice(&u16_be(f_ef));
        read_code.push(OP_IFNULL);
        read_code.extend_from_slice(&11i16.to_be_bytes());
        read_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        read_code.extend_from_slice(&u16_be(f_mut));
        read_code.push(OP_INVOKEVIRTUAL);
        read_code.extend_from_slice(&u16_be(m_len));
        read_code.extend_from_slice(&[OP_IRETURN, 0x03, OP_IRETURN]);
        b.add_method(
            0x0001,
            "readBoth",
            "()I",
            2,
            1,
            read_code,
            vec![(0, 10), (7, 11), (15, 13)],
        );

        // 0: aload_0; 1: aconst_null; 2: putfield efVal;
        // 5: aload_0; 6: aconst_null; 7: putfield mutVal; 10: return
        let mut upd_code = vec![OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD];
        upd_code.extend_from_slice(&u16_be(f_ef));
        upd_code.extend_from_slice(&[OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD]);
        upd_code.extend_from_slice(&u16_be(f_mut));
        upd_code.push(OP_RETURN);
        b.add_method(0x0001, "update", "()V", 2, 1, upd_code, vec![(0, 20)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.mutVal" is null
	at com.example.EfBox.readBoth(EfBox.java:11)"#;

        let without_summary = slice_crash_trace(trace, std::slice::from_ref(&cv)).unwrap();
        assert!(without_summary.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter && bp.bci == 1
        }));
        assert!(without_summary.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.bci == 2
        }));

        let summary = ClasspathSummary {
            version: 1,
            classpath_fingerprint: [0u8; 32],
            methods: Vec::new(),
            effectively_final_fields: vec![EffectivelyFinalField {
                owner: "com/example/EfBox".to_string(),
                name: "efVal".to_string(),
                descriptor: "Ljava/lang/String;".to_string(),
                ef_flags: EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED,
            }],
        };

        let with_summary = slice_crash_trace_with_summary(trace, &[cv], Some(&summary)).unwrap();
        let bps = &with_summary.target_bci_set.breakpoints;
        assert!(!bps.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter && bp.bci == 1
        }));
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter && bp.bci == 8
        }));
        assert!(!bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.bci == 2
        }));
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.bci == 7
        }));
    }

    #[test]
    fn post_dom_tree_chk_handles_diamond_loop_and_infinite_loop() {
        let mk_insn = |bci: u32, opcode: u8| Instruction {
            bci,
            opcode,
            len: 1,
            wide: false,
            operand: Operand::None,
        };

        // 1. Diamond: 0 -> {1, 2}, 1 -> 3, 2 -> 3, 3 -> exit(4)
        let diamond_insns = vec![
            mk_insn(0, OP_IFEQ),
            mk_insn(3, OP_GOTO),
            mk_insn(6, OP_NOP),
            mk_insn(7, OP_RETURN),
        ];
        let diamond_blocks = vec![
            BasicBlock {
                start_idx: 0,
                end_idx: 0,
                normal_succs: vec![1, 2],
                succs: vec![1, 2],
            },
            BasicBlock {
                start_idx: 1,
                end_idx: 1,
                normal_succs: vec![3],
                succs: vec![3],
            },
            BasicBlock {
                start_idx: 2,
                end_idx: 2,
                normal_succs: vec![3],
                succs: vec![3],
            },
            BasicBlock {
                start_idx: 3,
                end_idx: 3,
                normal_succs: vec![4],
                succs: vec![4],
            },
        ];
        let pdom = PostDomTree::build(&diamond_blocks);
        assert_eq!(pdom.ipdom[3], 4);
        assert_eq!(pdom.ipdom[1], 3);
        assert_eq!(pdom.ipdom[2], 3);
        assert_eq!(pdom.ipdom[0], 3);
        assert!(pdom.post_dominates(3, 0));
        assert!(!pdom.post_dominates(1, 0));
        assert!(!pdom.post_dominates(0, 3));
        let cdg = compute_cdg(&diamond_insns, &diamond_blocks);
        assert_eq!(cdg, vec![vec![], vec![0], vec![0], vec![]]);

        // 2. While loop: 0 -> 1, 1 -> {2, 3}, 2 -> 1, 3 -> exit(4)
        let loop_insns = vec![
            mk_insn(0, OP_NOP),
            mk_insn(1, OP_IFEQ),
            mk_insn(4, OP_GOTO),
            mk_insn(7, OP_RETURN),
        ];
        let loop_blocks = vec![
            BasicBlock {
                start_idx: 0,
                end_idx: 0,
                normal_succs: vec![1],
                succs: vec![1],
            },
            BasicBlock {
                start_idx: 1,
                end_idx: 1,
                normal_succs: vec![2, 3],
                succs: vec![2, 3],
            },
            BasicBlock {
                start_idx: 2,
                end_idx: 2,
                normal_succs: vec![1],
                succs: vec![1],
            },
            BasicBlock {
                start_idx: 3,
                end_idx: 3,
                normal_succs: vec![4],
                succs: vec![4],
            },
        ];
        let loop_pdom = PostDomTree::build(&loop_blocks);
        assert_eq!(loop_pdom.ipdom[3], 4);
        assert_eq!(loop_pdom.ipdom[1], 3);
        assert_eq!(loop_pdom.ipdom[2], 1);
        assert_eq!(loop_pdom.ipdom[0], 1);
        let loop_cdg = compute_cdg(&loop_insns, &loop_blocks);
        assert_eq!(loop_cdg, vec![vec![], vec![1], vec![1], vec![]]);

        // 3. Infinite loop branch: 0 -> {1, 2}, 1 -> exit(4), 2 -> 3, 3 -> 2
        let inf_insns = vec![
            mk_insn(0, OP_IFEQ),
            mk_insn(3, OP_RETURN),
            mk_insn(4, OP_NOP),
            mk_insn(5, OP_GOTO),
        ];
        let inf_blocks = vec![
            BasicBlock {
                start_idx: 0,
                end_idx: 0,
                normal_succs: vec![1, 2],
                succs: vec![1, 2],
            },
            BasicBlock {
                start_idx: 1,
                end_idx: 1,
                normal_succs: vec![4],
                succs: vec![4],
            },
            BasicBlock {
                start_idx: 2,
                end_idx: 2,
                normal_succs: vec![3],
                succs: vec![3],
            },
            BasicBlock {
                start_idx: 3,
                end_idx: 3,
                normal_succs: vec![2],
                succs: vec![2],
            },
        ];
        let inf_pdom = PostDomTree::build(&inf_blocks);
        assert_eq!(inf_pdom.ipdom[0], 4);
        let inf_cdg = compute_cdg(&inf_insns, &inf_blocks);
        assert_eq!(inf_cdg, vec![vec![], vec![0], vec![0], vec![0]]);
    }

    #[test]
    fn try_catch_blocks_do_not_create_spurious_cdg_edges() {
        use super::super::parser::test_builder::ClassBuilder;
        use super::super::parser::{ExceptionHandler, LineNumberEntry, ACC_PUBLIC};

        let mut cb = ClassBuilder::new("com/example/TryBox");
        cb.add_field(0x0002, "flag", "Z");
        cb.add_field(0x0002, "msg", "Ljava/lang/String;");
        let f_flag = cb.add_fieldref("com/example/TryBox", "flag", "Z");
        let f_msg = cb.add_fieldref("com/example/TryBox", "msg", "Ljava/lang/String;");
        let m_helper = cb.add_methodref("com/example/TryBox", "helper", "()V");
        let m_len = cb.add_methodref("java/lang/String", "length", "()I");

        cb.add_method_full(
            ACC_PUBLIC,
            "helper",
            "()V",
            1,
            1,
            Some(vec![OP_RETURN]),
            Vec::new(),
            vec![LineNumberEntry {
                start_pc: 0,
                line_number: 5,
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        // try { if (flag) { helper(); } return msg.length(); } catch (Exception e) { return 0; }
        // 0: aload_0; 1: getfield flag; 4: ifeq +7 (->11);
        // 7: aload_0; 8: invokevirtual helper;
        // 11: aload_0; 12: getfield msg; 15: invokevirtual length; 18: ireturn;
        // 19: astore_1; 20: iconst_0; 21: ireturn
        let mut run_code = vec![OP_ALOAD_0, OP_GETFIELD];
        run_code.extend_from_slice(&u16_be(f_flag));
        run_code.push(OP_IFEQ);
        run_code.extend_from_slice(&7i16.to_be_bytes());
        run_code.extend_from_slice(&[OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        run_code.extend_from_slice(&u16_be(m_helper));
        run_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        run_code.extend_from_slice(&u16_be(f_msg));
        run_code.push(OP_INVOKEVIRTUAL);
        run_code.extend_from_slice(&u16_be(m_len));
        run_code.extend_from_slice(&[OP_IRETURN, OP_ASTORE_1, 0x03, OP_IRETURN]);

        cb.add_method_full(
            ACC_PUBLIC,
            "run",
            "()I",
            2,
            2,
            Some(run_code),
            vec![ExceptionHandler {
                start_pc: 0,
                end_pc: 19,
                handler_pc: 19,
                catch_type: Some("java/lang/Exception".to_string()),
            }],
            vec![
                LineNumberEntry {
                    start_pc: 0,
                    line_number: 10,
                },
                LineNumberEntry {
                    start_pc: 7,
                    line_number: 11,
                },
                LineNumberEntry {
                    start_pc: 11,
                    line_number: 13,
                },
                LineNumberEntry {
                    start_pc: 19,
                    line_number: 15,
                },
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let bytes = cb.build();
        let cv = parse_class(&bytes).unwrap();
        let run_method = cv.methods.iter().find(|m| m.name == "run").unwrap();
        let analysis = analyze_method(&cv, run_method, run_method.code.as_ref().unwrap()).unwrap();

        let b_helper = analysis.insn_to_block[analysis.bci_to_idx[&8]];
        let b_msg = analysis.insn_to_block[analysis.bci_to_idx[&12]];
        let b_catch = analysis.insn_to_block[analysis.bci_to_idx[&19]];

        assert_eq!(analysis.cdg_block_preds[b_helper], vec![4]);
        assert!(
            analysis.cdg_block_preds[b_msg].is_empty(),
            "post-if block inside try must not inherit spurious CDG edge via catch handler"
        );
        assert!(
            analysis.cdg_block_preds[b_catch].is_empty(),
            "catch handler must not be control-dependent on try-region blocks"
        );

        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.msg" is null
	at com.example.TryBox.run(TryBox.java:13)"#;
        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(!res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r.contains("flag")));
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/TryBox.msg:Ljava/lang/String;"));
    }

    #[test]
    fn slices_array_element_read_and_discovers_field_scoped_astore_mutators() {
        let mut b = MiniClassBuilder::new("com/example/ArrBox", "java/lang/Object");
        b.add_field(0x0002, "arrA", "[Ljava/lang/Object;");
        b.add_field(0x0002, "arrB", "[Ljava/lang/Object;");
        let f_arr_a = b.fieldref("com/example/ArrBox", "arrA", "[Ljava/lang/Object;");
        let f_arr_b = b.fieldref("com/example/ArrBox", "arrB", "[Ljava/lang/Object;");
        let m_tostr = b.methodref("java/lang/Object", "toString", "()Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");

        // readA(): 0: aload_0; 1: getfield arrA; 4: iconst_0; 5: aaload; 6: invokevirtual toString; 9: invokevirtual length; 12: ireturn
        let mut read_code = vec![OP_ALOAD_0, OP_GETFIELD];
        read_code.extend_from_slice(&u16_be(f_arr_a));
        read_code.extend_from_slice(&[0x03, 0x32, OP_INVOKEVIRTUAL]); // iconst_0, aaload
        read_code.extend_from_slice(&u16_be(m_tostr));
        read_code.push(OP_INVOKEVIRTUAL);
        read_code.extend_from_slice(&u16_be(m_len));
        read_code.push(OP_IRETURN);
        b.add_method(0x0001, "readA", "()I", 3, 1, read_code, vec![(0, 10), (5, 11)]);

        // writeA(Object v): 0: aload_0; 1: getfield arrA; 4: iconst_0; 5: aload_1; 6: aastore; 7: return
        let mut write_a = vec![OP_ALOAD_0, OP_GETFIELD];
        write_a.extend_from_slice(&u16_be(f_arr_a));
        write_a.extend_from_slice(&[0x03, OP_ALOAD_1, 0x53, OP_RETURN]);
        b.add_method(
            0x0001,
            "writeA",
            "(Ljava/lang/Object;)V",
            3,
            2,
            write_a,
            vec![(0, 20)],
        );

        // writeB(Object v): mutates arrB, should NOT match arrA read!
        let mut write_b = vec![OP_ALOAD_0, OP_GETFIELD];
        write_b.extend_from_slice(&u16_be(f_arr_b));
        write_b.extend_from_slice(&[0x03, OP_ALOAD_1, 0x53, OP_RETURN]);
        b.add_method(
            0x0001,
            "writeB",
            "(Ljava/lang/Object;)V",
            3,
            2,
            write_b,
            vec![(0, 30)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.Object.toString()" because "this.arrA[0]" is null
	at com.example.ArrBox.readA(ArrBox.java:11)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/ArrBox.arrA:[Ljava/lang/Object;[]"));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "readA"
                && bp.bci == 5
        }));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite
                && bp.method_name == "writeA"
                && bp.bci == 6
        }));
        assert!(!res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.method_name == "writeB"
        }));
    }

    #[test]
    fn slices_untyped_array_parameter_read_discovers_astore_mutator() {
        let mut b = MiniClassBuilder::new("com/example/ParamArr", "java/lang/Object");

        // static readParam(int[] xs): 0: aload_0; 1: iconst_0; 2: iaload; 3: ireturn
        b.add_method(
            0x0009,
            "readParam",
            "([I)I",
            2,
            1,
            vec![OP_ALOAD_0, 0x03, OP_IALOAD, OP_IRETURN],
            vec![(0, 10)],
        );
        // static writeParam(int[] xs): 0: aload_0; 1: iconst_0; 2: iconst_1; 3: iastore; 4: return
        b.add_method(
            0x0009,
            "writeParam",
            "([I)V",
            3,
            1,
            vec![OP_ALOAD_0, 0x03, 0x04, 0x4F, OP_RETURN],
            vec![(0, 20)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot load from int array because "xs" is null
	at com.example.ParamArr.readParam(ParamArr.java:10)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "array_element"));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "readParam"
                && bp.bci == 2
        }));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite
                && bp.method_name == "writeParam"
                && bp.bci == 3
        }));
    }

    #[test]
    fn collection_or_atomic_filters_mutators_by_field_key() {
        let mut b = MiniClassBuilder::new("com/example/AtomicBox", "java/lang/Object");
        b.add_field(
            0x0002,
            "counterA",
            "Ljava/util/concurrent/atomic/AtomicInteger;",
        );
        b.add_field(
            0x0002,
            "counterB",
            "Ljava/util/concurrent/atomic/AtomicInteger;",
        );
        b.add_field(0x0002, "msg", "Ljava/lang/String;");

        let f_ca = b.fieldref(
            "com/example/AtomicBox",
            "counterA",
            "Ljava/util/concurrent/atomic/AtomicInteger;",
        );
        let f_cb = b.fieldref(
            "com/example/AtomicBox",
            "counterB",
            "Ljava/util/concurrent/atomic/AtomicInteger;",
        );
        let f_msg = b.fieldref("com/example/AtomicBox", "msg", "Ljava/lang/String;");
        let m_get = b.methodref("java/util/concurrent/atomic/AtomicInteger", "get", "()I");
        let m_inc = b.methodref(
            "java/util/concurrent/atomic/AtomicInteger",
            "incrementAndGet",
            "()I",
        );
        let m_len = b.methodref("java/lang/String", "length", "()I");

        // readA(): 0: aload_0; 1: getfield counterA; 4: invokevirtual get; 7: ifeq +11 (->18);
        // 10: aload_0; 11: getfield msg; 14: invokevirtual length; 17: ireturn;
        // 18: iconst_0; 19: ireturn
        let mut read_code = vec![OP_ALOAD_0, OP_GETFIELD];
        read_code.extend_from_slice(&u16_be(f_ca));
        read_code.push(OP_INVOKEVIRTUAL);
        read_code.extend_from_slice(&u16_be(m_get));
        read_code.push(OP_IFEQ);
        read_code.extend_from_slice(&11i16.to_be_bytes());
        read_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        read_code.extend_from_slice(&u16_be(f_msg));
        read_code.push(OP_INVOKEVIRTUAL);
        read_code.extend_from_slice(&u16_be(m_len));
        read_code.extend_from_slice(&[OP_IRETURN, 0x03, OP_IRETURN]);
        b.add_method(
            0x0001,
            "readA",
            "()I",
            2,
            1,
            read_code,
            vec![(0, 10), (10, 11), (18, 12)],
        );

        let mut inc_a = vec![OP_ALOAD_0, OP_GETFIELD];
        inc_a.extend_from_slice(&u16_be(f_ca));
        inc_a.push(OP_INVOKEVIRTUAL);
        inc_a.extend_from_slice(&u16_be(m_inc));
        inc_a.extend_from_slice(&[OP_POP, OP_RETURN]);
        b.add_method(0x0001, "incA", "()V", 2, 1, inc_a, vec![(0, 20)]);

        let mut inc_b = vec![OP_ALOAD_0, OP_GETFIELD];
        inc_b.extend_from_slice(&u16_be(f_cb));
        inc_b.push(OP_INVOKEVIRTUAL);
        inc_b.extend_from_slice(&u16_be(m_inc));
        inc_b.extend_from_slice(&[OP_POP, OP_RETURN]);
        b.add_method(0x0001, "incB", "()V", 2, 1, inc_b, vec![(0, 30)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.msg" is null
	at com.example.AtomicBox.readA(AtomicBox.java:11)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        let bps = &res.target_bci_set.breakpoints;
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "readA"
                && bp.bci == 4
        }));
        assert!(bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite
                && bp.method_name == "incA"
                && bp.bci == 4
        }));
        assert!(!bps.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.method_name == "incB"
        }));
    }

    #[test]
    fn excludes_suppressed_frames_and_bounds_multi_exception_logs() {
        let mut b = MiniClassBuilder::new("com/example/Box", "java/lang/Object");
        b.add_field(0x0002, "fieldRun", "Ljava/lang/String;");
        b.add_field(0x0002, "fieldClose", "Ljava/lang/String;");
        b.add_field(0x0002, "fieldSecond", "Ljava/lang/String;");
        let f_run = b.fieldref("com/example/Box", "fieldRun", "Ljava/lang/String;");
        let f_close = b.fieldref("com/example/Box", "fieldClose", "Ljava/lang/String;");
        let f_sec = b.fieldref("com/example/Box", "fieldSecond", "Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");

        for (mname, fref, line) in [("run", f_run, 11u16), ("close", f_close, 20), ("second", f_sec, 30)] {
            let mut code = vec![OP_ALOAD_0, OP_GETFIELD];
            code.extend_from_slice(&u16_be(fref));
            code.push(OP_INVOKEVIRTUAL);
            code.extend_from_slice(&u16_be(m_len));
            code.push(OP_IRETURN);
            b.add_method(0x0001, mname, "()I", 2, 1, code, vec![(0, line)]);
        }

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();

        // 1. Active exception followed by Suppressed: (and nested Caused by: inside Suppressed:)
        let trace_sup = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.fieldRun" is null
	at com.example.Box.run(Box.java:11)
	Suppressed: java.io.IOException: close failed
		at com.example.Box.close(Box.java:20)
	Caused by: java.lang.IllegalStateException: nested suppressed cause
		at com.example.Box.second(Box.java:30)"#;
        let res_sup = slice_crash_trace(trace_sup, std::slice::from_ref(&cv)).unwrap();
        assert_eq!(
            res_sup.parsed_trace.exception_type.as_deref(),
            Some("java.lang.NullPointerException")
        );
        assert_eq!(res_sup.resolved_frames.len(), 1);
        assert_eq!(res_sup.resolved_frames[0].method_name, "run");
        assert!(!res_sup
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r.contains("fieldClose") || r.contains("fieldSecond")));

        // 2. Wrapper -> Suppressed -> Caused by -> Suppressed
        let trace_chain = r#"java.lang.RuntimeException: outer
	at com.example.Box.second(Box.java:30)
	Suppressed: java.io.IOException: sup1
		at com.example.Box.close(Box.java:20)
Caused by: java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.fieldRun" is null
	at com.example.Box.run(Box.java:11)
	Suppressed: java.io.IOException: sup2
		at com.example.Box.close(Box.java:20)"#;
        let res_chain = slice_crash_trace(trace_chain, std::slice::from_ref(&cv)).unwrap();
        assert_eq!(
            res_chain.parsed_trace.exception_type.as_deref(),
            Some("java.lang.NullPointerException")
        );
        assert_eq!(res_chain.resolved_frames.len(), 1);
        assert_eq!(res_chain.resolved_frames[0].method_name, "run");

        // 3. Multi-exception log stops at first exception block's frame_end_idx
        let trace_multi = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.fieldRun" is null
	at com.example.Box.run(Box.java:11)

java.lang.IllegalStateException: second unrelated failure
	at com.example.Box.second(Box.java:30)
Caused by: java.lang.RuntimeException: second cause
	at com.example.Box.close(Box.java:20)"#;
        let res_multi = slice_crash_trace(trace_multi, &[cv]).unwrap();
        assert_eq!(
            res_multi.parsed_trace.exception_type.as_deref(),
            Some("java.lang.NullPointerException")
        );
        assert_eq!(res_multi.resolved_frames.len(), 1);
        assert_eq!(res_multi.resolved_frames[0].method_name, "run");
    }

    #[test]
    fn inter_frame_tainted_param_filtering_excludes_untainted_arg_fields() {
        let mut b = MiniClassBuilder::new("com/example/ParamFilter", "java/lang/Object");
        b.add_field(0x0002, "fieldA", "Ljava/lang/String;");
        b.add_field(0x0002, "fieldB", "Ljava/lang/String;");
        let f_a = b.fieldref("com/example/ParamFilter", "fieldA", "Ljava/lang/String;");
        let f_b = b.fieldref("com/example/ParamFilter", "fieldB", "Ljava/lang/String;");
        let m_check = b.methodref(
            "com/example/ParamFilter",
            "check",
            "(Ljava/lang/String;Ljava/lang/String;)I",
        );
        let m_len = b.methodref("java/lang/String", "length", "()I");

        // check(String a, String b): 0: aload_2; 1: invokevirtual length; 4: ireturn
        // Only parameter 2 (b) is tainted; parameter 1 (a) is never read!
        let mut check_code = vec![OP_ALOAD_2, OP_INVOKEVIRTUAL];
        check_code.extend_from_slice(&u16_be(m_len));
        check_code.push(OP_IRETURN);
        b.add_method(
            0x0001,
            "check",
            "(Ljava/lang/String;Ljava/lang/String;)I",
            1,
            3,
            check_code,
            vec![(0, 10)],
        );

        // entry(): 0: aload_0; 1: aload_0; 2: getfield fieldA; 5: aload_0; 6: getfield fieldB;
        // 9: invokevirtual check; 12: ireturn
        let mut entry_code = vec![OP_ALOAD_0, OP_ALOAD_0, OP_GETFIELD];
        entry_code.extend_from_slice(&u16_be(f_a));
        entry_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        entry_code.extend_from_slice(&u16_be(f_b));
        entry_code.push(OP_INVOKEVIRTUAL);
        entry_code.extend_from_slice(&u16_be(m_check));
        entry_code.push(OP_IRETURN);
        b.add_method(0x0001, "entry", "()I", 3, 1, entry_code, vec![(0, 20)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "b" is null
	at com.example.ParamFilter.check(ParamFilter.java:10)
	at com.example.ParamFilter.entry(ParamFilter.java:20)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/ParamFilter.fieldB:Ljava/lang/String;"));
        assert!(!res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/ParamFilter.fieldA:Ljava/lang/String;"));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "entry"
                && bp.bci == 6
        }));
        assert!(!res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::WindowOpenAfter
                && bp.method_name == "entry"
                && bp.bci == 2
        }));
    }

    #[test]
    fn class_map_first_wins_uses_first_classview() {
        let build_dup = |field_name: &str, with_mutator: bool| -> Vec<u8> {
            let mut b = MiniClassBuilder::new("com/example/DupClass", "java/lang/Object");
            b.add_field(0x0002, field_name, "Ljava/lang/String;");
            let f_ref = b.fieldref("com/example/DupClass", field_name, "Ljava/lang/String;");
            let m_len = b.methodref("java/lang/String", "length", "()I");

            let mut read_code = vec![OP_ALOAD_0, OP_GETFIELD];
            read_code.extend_from_slice(&u16_be(f_ref));
            read_code.push(OP_INVOKEVIRTUAL);
            read_code.extend_from_slice(&u16_be(m_len));
            read_code.push(OP_IRETURN);
            b.add_method(0x0001, "readVal", "()I", 2, 1, read_code, vec![(0, 10)]);

            if with_mutator {
                let mut mut_code = vec![OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD];
                mut_code.extend_from_slice(&u16_be(f_ref));
                mut_code.push(OP_RETURN);
                b.add_method(
                    0x0001,
                    "mutateShadowed",
                    "()V",
                    2,
                    1,
                    mut_code,
                    vec![(0, 20)],
                );
            }
            b.build()
        };

        let bytes1 = build_dup("primary", false);
        let bytes2 = build_dup("shadowed", true);
        let cv1 = parse_class(&bytes1).unwrap();
        let cv2 = parse_class(&bytes2).unwrap();

        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "s" is null
	at com.example.DupClass.readVal(DupClass.java:10)"#;

        let res = slice_crash_trace(trace, &[cv1, cv2]).unwrap();
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/DupClass.primary:Ljava/lang/String;"));
        assert!(!res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/DupClass.shadowed:Ljava/lang/String;"));
        assert!(!res
            .target_bci_set
            .breakpoints
            .iter()
            .any(|bp| bp.method_name == "mutateShadowed"));
    }

    #[test]
    fn varhandle_filters_mutators_by_field_key_and_supports_acquire_release() {
        let mut b = MiniClassBuilder::new("com/example/VhPair", "java/lang/Object");
        b.add_field(0x0018, "VH_A", "Ljava/lang/invoke/VarHandle;");
        b.add_field(0x0018, "VH_B", "Ljava/lang/invoke/VarHandle;");
        let f_vha = b.fieldref("com/example/VhPair", "VH_A", "Ljava/lang/invoke/VarHandle;");
        let f_vhb = b.fieldref("com/example/VhPair", "VH_B", "Ljava/lang/invoke/VarHandle;");
        let m_acq = b.methodref(
            "java/lang/invoke/VarHandle",
            "getAcquire",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let m_rel = b.methodref(
            "java/lang/invoke/VarHandle",
            "setRelease",
            "(Ljava/lang/Object;Ljava/lang/Object;)V",
        );
        let m_tostr = b.methodref("java/lang/Object", "toString", "()Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");

        let mut read_a = vec![OP_GETSTATIC];
        read_a.extend_from_slice(&u16_be(f_vha));
        read_a.extend_from_slice(&[OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        read_a.extend_from_slice(&u16_be(m_acq));
        read_a.push(OP_INVOKEVIRTUAL);
        read_a.extend_from_slice(&u16_be(m_tostr));
        read_a.push(OP_INVOKEVIRTUAL);
        read_a.extend_from_slice(&u16_be(m_len));
        read_a.push(OP_IRETURN);
        b.add_method(0x0001, "readA", "()I", 3, 1, read_a, vec![(0, 10), (7, 11)]);

        let mut write_a = vec![OP_GETSTATIC];
        write_a.extend_from_slice(&u16_be(f_vha));
        write_a.extend_from_slice(&[OP_ALOAD_0, OP_ALOAD_1, OP_INVOKEVIRTUAL]);
        write_a.extend_from_slice(&u16_be(m_rel));
        write_a.push(OP_RETURN);
        b.add_method(
            0x0001,
            "writeA",
            "(Ljava/lang/Object;)V",
            3,
            2,
            write_a,
            vec![(0, 20)],
        );

        let mut write_b = vec![OP_GETSTATIC];
        write_b.extend_from_slice(&u16_be(f_vhb));
        write_b.extend_from_slice(&[OP_ALOAD_0, OP_ALOAD_1, OP_INVOKEVIRTUAL]);
        write_b.extend_from_slice(&u16_be(m_rel));
        write_b.push(OP_RETURN);
        b.add_method(
            0x0001,
            "writeB",
            "(Ljava/lang/Object;)V",
            3,
            2,
            write_b,
            vec![(0, 30)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.Object.toString()" because "v" is null
	at com.example.VhPair.readA(VhPair.java:11)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "java/lang/invoke/VarHandle#getAcquire"));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite
                && bp.method_name == "writeA"
                && bp.bci == 5
        }));
        assert!(!res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.method_name == "writeB"
        }));
    }

    #[test]
    fn ag_stat_14_parses_loader_module_version_and_hidden_lambda_stack_frames() {
        for line in [
            "at plugin-loader/com.example.module@1.0/com.example.Work.run(Work.java:42)",
            "at plugin-loader/com.example.module/com.example.Work.run(Work.java:42)",
            "at app//com.example.Work.run(Work.java:42)",
            "at com.example.module@1.0/com.example.Work.run(Work.java:42)",
            "at java.base/com.example.Work.run(Work.java:42)",
            "at plugin/subloader/com.example.module@1.0/com.example.Work.run(Work.java:42)",
            "at My Loader/com.example.module@1.0/com.example.Work.run(Work.java:42)",
        ] {
            let parsed = parse_stack_frame_line(line)
                .unwrap_or_else(|| panic!("expected frame to parse: {line}"));
            assert_eq!(parsed.class_name, "com.example.Work", "{line}");
            assert_eq!(parsed.internal_class_name, "com/example/Work", "{line}");
            assert_eq!(parsed.method_name, "run", "{line}");
            assert_eq!(parsed.source_file.as_deref(), Some("Work.java"), "{line}");
            assert_eq!(parsed.line_number, Some(42), "{line}");
            assert!(!parsed.is_lambda, "{line}");
        }

        let default_pkg = parse_stack_frame_line(
            "at plugin-loader/com.example.module@1.0/DefaultPkgWork.run(DefaultPkgWork.java:5)",
        )
        .unwrap();
        assert_eq!(default_pkg.class_name, "DefaultPkgWork");
        assert_eq!(default_pkg.internal_class_name, "DefaultPkgWork");
        assert_eq!(default_pkg.method_name, "run");

        for lambda_line in [
            "at com.example.Work$$Lambda$42/0x0000000800c01000.run(Unknown Source)",
            "at plugin-loader/com.example.module@1.0/com.example.Work$$Lambda$42/0x0000000800c01000.run(Unknown Source)",
        ] {
            let f = parse_stack_frame_line(lambda_line).unwrap();
            assert_eq!(f.class_name, "com.example.Work$$Lambda$42/0x0000000800c01000");
            assert_eq!(
                f.internal_class_name,
                "com/example/Work$$Lambda$42/0x0000000800c01000"
            );
            assert_eq!(f.method_name, "run");
            assert!(f.is_lambda);
        }

        let hidden_plain = parse_stack_frame_line(
            "at plugin-loader/com.example.module@1.0/com.example.Work/0x00007f8a1234.run(Unknown Source)",
        )
        .unwrap();
        assert_eq!(hidden_plain.class_name, "com.example.Work/0x00007f8a1234");
        assert_eq!(hidden_plain.internal_class_name, "com/example/Work/0x00007f8a1234");

        for bad in [
            "at /com.example.Work.run(Work.java:1)",
            "at app///com.example.Work.run(Work.java:1)",
            "at @1.0/com.example.Work.run(Work.java:1)",
            "at plugin-loader/com.example.module@1.0/(Work.java:1)",
        ] {
            assert!(
                parse_stack_frame_line(bad).is_none(),
                "malformed frame must be rejected: {bad}"
            );
        }

        // End-to-end `slice_crash_trace` resolves loader/module@version frames and hidden classes.
        let mut b = MiniClassBuilder::new("com/example/Work", "java/lang/Object");
        b.add_field(0x0002, "state", "Ljava/lang/String;");
        let f_state = b.fieldref("com/example/Work", "state", "Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");

        let mut run_code = vec![OP_ALOAD_0, OP_GETFIELD];
        run_code.extend_from_slice(&u16_be(f_state));
        run_code.push(OP_INVOKEVIRTUAL);
        run_code.extend_from_slice(&u16_be(m_len));
        run_code.push(OP_IRETURN);
        b.add_method(0x0001, "run", "()I", 2, 1, run_code, vec![(0, 42)]);

        let mut clear_code = vec![OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD];
        clear_code.extend_from_slice(&u16_be(f_state));
        clear_code.push(OP_RETURN);
        b.add_method(0x0001, "clear", "()V", 2, 1, clear_code, vec![(0, 60)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "this.state" is null
	at plugin-loader/com.example.module@1.0/com.example.Work.run(Work.java:42)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert_eq!(res.resolved_frames.len(), 1);
        assert!(res
            .target_bci_set
            .causal_shared_reads
            .iter()
            .any(|r| r == "com/example/Work.state:Ljava/lang/String;"));
        assert!(res.target_bci_set.breakpoints.iter().any(|bp| {
            bp.role == BreakpointRole::ConflictWrite && bp.method_name == "clear"
        }));

        // Hidden non-lambda class frame also resolves via `find_class_for_frame`.
        let mut class_map = HashMap::new();
        let bytes2 = bytes;
        let cv2 = parse_class(&bytes2).unwrap();
        class_map.insert("com/example/Work", &cv2);
        assert!(find_class_for_frame(&class_map, &hidden_plain.internal_class_name).is_some());
    }

    #[test]
    fn ah_stat_12_simulated_stack_respects_method_max_stack_beyond_128_and_caps_runaway() {
        // Build a valid deep-operand-stack method pushing 130 stack values (this.state + 129 ints)
        // into a 130-argument sink method whose param 0 (this.state) triggers NPE.
        assert_eq!(simulated_stack_cap(0), MIN_SIMULATED_STACK_CAP);
        assert_eq!(simulated_stack_cap(135), 135);
        assert_eq!(simulated_stack_cap(u16::MAX), MAX_SIMULATED_STACK_CAP);

        let mut sink_desc = String::from("(Ljava/lang/String;");
        for _ in 0..129 {
            sink_desc.push('I');
        }
        sink_desc.push_str(")I");

        let mut b = MiniClassBuilder::new("com/example/DeepWork", "java/lang/Object");
        b.add_field(0x0002, "state", "Ljava/lang/String;");
        let f_state = b.fieldref("com/example/DeepWork", "state", "Ljava/lang/String;");
        let m_len = b.methodref("java/lang/String", "length", "()I");
        let m_sink = b.methodref("com/example/DeepWork", "sink", &sink_desc);

        // sink(String s, int... x129): ALOAD_0, INVOKEVIRTUAL String.length(), IRETURN
        let mut sink_code = vec![OP_ALOAD_0, OP_INVOKEVIRTUAL];
        sink_code.extend_from_slice(&u16_be(m_len));
        sink_code.push(OP_IRETURN);
        b.add_method(0x0009, "sink", &sink_desc, 2, 130, sink_code, vec![(0, 42)]);

        // caller(): ALOAD_0, GETFIELD state, 129 x ICONST_0, INVOKESTATIC sink, IRETURN
        // Operand stack peak = 130 (> 128), max_stack = 132.
        let mut caller_code = vec![OP_ALOAD_0, OP_GETFIELD];
        caller_code.extend_from_slice(&u16_be(f_state));
        for _ in 0..129 {
            caller_code.push(0x03); // OP_ICONST_0
        }
        caller_code.push(OP_INVOKESTATIC);
        caller_code.extend_from_slice(&u16_be(m_sink));
        caller_code.push(OP_IRETURN);
        b.add_method(0x0001, "caller", "()I", 132, 1, caller_code, vec![(0, 15)]);

        let mut clear_code = vec![OP_ALOAD_0, OP_ACONST_NULL, OP_PUTFIELD];
        clear_code.extend_from_slice(&u16_be(f_state));
        clear_code.push(OP_RETURN);
        b.add_method(0x0001, "clear", "()V", 2, 1, clear_code, vec![(0, 60)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let trace = r#"java.lang.NullPointerException: Cannot invoke "java.lang.String.length()" because "s" is null
	at com.example.DeepWork.sink(DeepWork.java:42)
	at com.example.DeepWork.caller(DeepWork.java:15)"#;

        let res = slice_crash_trace(trace, &[cv]).unwrap();
        assert_eq!(res.resolved_frames.len(), 2);
        assert!(
            res.target_bci_set
                .causal_shared_reads
                .iter()
                .any(|r| r == "com/example/DeepWork.state:Ljava/lang/String;"),
            "deep operand stack (>128) must not truncate producer for arg 0: {:?}",
            res.target_bci_set
        );
        assert!(
            res.target_bci_set
                .breakpoints
                .iter()
                .any(|bp| bp.role == BreakpointRole::ConflictWrite && bp.method_name == "clear"),
            "missing ConflictWrite breakpoint from deep call chain: {:?}",
            res.target_bci_set
        );

        // Safety cap still bounds runaway malformed stacks at `stack_cap`.
        let mut cap_state = DataflowState::default();
        let cap = simulated_stack_cap(u16::MAX);
        let cv_ref = parse_class(&bytes).unwrap();
        for bci in 0..=(cap as u32 + 10) {
            let mut deps = BTreeSet::new();
            let mut unmod = false;
            let mut call_args = None;
            let mut arr_ref = None;
            step_instruction(
                &Instruction {
                    bci,
                    opcode: 0x03, // OP_ICONST_0
                    len: 1,
                    wide: false,
                    operand: Operand::None,
                },
                &cv_ref,
                &mut cap_state,
                1,
                cap,
                &mut deps,
                &mut unmod,
                &mut call_args,
                &mut arr_ref,
            );
        }
        assert_eq!(cap_state.stack.len(), MAX_SIMULATED_STACK_CAP);
    }
}
