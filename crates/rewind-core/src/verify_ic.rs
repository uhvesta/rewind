//! Incremental vs. clean compilation ABI and bytecode verifier across Java, Kotlin, and Scala.
//!
//! Parses `.class` files directly according to the JVMS specification and canonicalizes constant
//! pool references, class attributes, fields, methods, `@kotlin.Metadata`, and bytecode streams
//! into index-independent fingerprints so constant-pool permutations and debug line-table edits
//! produce zero false positives while real incremental-compilation staleness is pinpointed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

use crate::verify_cache::{
    copy_project_for_build_excluding, copy_project_preserving_incremental_state,
    find_project_dir_override_flag, parse_gradle_task_outcomes, run_gradlew_command,
    strip_project_dir_override_args, GradleInvocation, GradleInvocationOutput, TempDirGuard,
};

const CLASS_FILE_MAGIC: u32 = 0xCAFE_BABE;
const ACC_SYNTHETIC: u16 = 0x1000;
const MAX_CP_RESOLVE_DEPTH: usize = 24;
const MAX_CP_RESOLVE_NODES: usize = 131_072;
const MAX_CP_RESOLVE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ANNOTATION_DEPTH: usize = 32;
const DEFAULT_MAX_FINDINGS: usize = 128;

// ---------------------------------------------------------------------------
// Public Data Structures
// ---------------------------------------------------------------------------

/// Canonicalized representation of a JVM class field, independent of constant pool ordering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalField {
    pub name: String,
    pub descriptor: String,
    pub access_flags: u16,
    pub signature: Option<String>,
    pub constant_value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invisible_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_type_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invisible_type_annotations: Vec<String>,
}

/// Canonicalized formal parameter entry from a JVMS `MethodParameters` attribute.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalMethodParameter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub access_flags: u16,
}

/// Canonicalized representation of a JVM class method, independent of constant pool ordering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalMethod {
    pub name: String,
    pub descriptor: String,
    pub access_flags: u16,
    pub signature: Option<String>,
    pub exceptions: Vec<String>,
    pub canonical_code_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<CanonicalMethodParameter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invisible_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_parameter_annotations: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invisible_parameter_annotations: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_type_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invisible_type_annotations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation_default: Option<String>,
}

/// Index-independent ABI and bytecode fingerprint for a compiled `.class` file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassAbiFingerprint {
    pub class_name: String,
    pub major_version: u16,
    pub minor_version: u16,
    pub access_flags: u16,
    pub super_class: Option<String>,
    pub interfaces: Vec<String>,
    pub signature: Option<String>,
    pub permitted_subclasses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_components: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enclosing_method: Option<(String, Option<(String, String)>)>,
    pub has_kotlin_metadata: bool,
    pub kotlin_metadata_sha256: Option<String>,
    pub fields: Vec<CanonicalField>,
    pub methods: Vec<CanonicalMethod>,
    pub abi_sha256: String,
    pub bytecode_sha256: String,
    pub raw_sha256: String,
}

/// Classification of an incremental vs. clean compilation discrepancy.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcDiscrepancyKind {
    MissingInIncremental,
    StaleExtraInIncremental,
    AbiMismatch,
    ConstantValueDrift,
    InlineOrBytecodeDrift,
    KotlinMetadataDrift,
    ClassParseError,
}

/// Detailed finding for a single `.class` file that diverged between incremental and clean builds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IcDiscrepancy {
    pub relative_class_path: String,
    pub class_name: String,
    pub language_hint: String,
    pub kind: IcDiscrepancyKind,
    pub details: Vec<String>,
    pub incremental_abi_sha256: Option<String>,
    pub clean_abi_sha256: Option<String>,
    pub incremental_bytecode_sha256: Option<String>,
    pub clean_bytecode_sha256: Option<String>,
    pub remediation: String,
}

/// Aggregated comparison statistics and findings across two compiled class trees.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IcComparisonSummary {
    pub classes_compared: usize,
    pub exact_raw_matches: usize,
    pub cp_reordered_identical_count: usize,
    pub findings: Vec<IcDiscrepancy>,
    pub truncated: bool,
    /// Every discrepancy found, independent of the `max_findings` display limit.
    #[serde(default)]
    pub total_findings: usize,
    /// Discrepancies of kind `class_parse_error` (unreadable/unparseable classes), all of them.
    #[serde(default)]
    pub class_parse_errors: usize,
    /// Missing class directories and directory-walk errors; any entry makes a match impossible.
    #[serde(default)]
    pub scan_errors: Vec<String>,
}

/// Overall outcome of `verify-ic`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcVerdict {
    /// Both builds succeeded, at least one class was compared, and nothing diverged.
    Match,
    /// At least one class differs between the incremental and the clean build.
    Diverged,
    /// Nothing trustworthy was compared (build failure, zero classes, scan errors).
    #[default]
    Inconclusive,
}

/// Configuration for the 2-run incremental vs. clean compilation verifier.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyIcConfig {
    pub project_dir: PathBuf,
    #[serde(default = "default_verify_ic_tasks")]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default)]
    pub class_dirs: Vec<PathBuf>,
    #[serde(default = "default_max_findings")]
    pub max_findings: usize,
}

fn default_verify_ic_tasks() -> Vec<String> {
    vec!["classes".to_string(), "testClasses".to_string()]
}

const fn default_max_findings() -> usize {
    DEFAULT_MAX_FINDINGS
}

impl Default for VerifyIcConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: default_verify_ic_tasks(),
            gradle_args: Vec::new(),
            class_dirs: Vec::new(),
            max_findings: DEFAULT_MAX_FINDINGS,
        }
    }
}

/// Result of verifying incremental compilation outputs against a clean `--rerun-tasks` build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyIcReport {
    /// True only when `verdict == match`.
    pub clean_matches_incremental: bool,
    /// `match`, `diverged`, or `inconclusive` (nothing trustworthy was compared).
    #[serde(default)]
    pub verdict: IcVerdict,
    /// Plain-language reason for `verdict`.
    #[serde(default)]
    pub verdict_reason: String,
    /// Every discrepancy found, independent of `max_findings` (which only limits `findings`).
    #[serde(default)]
    pub total_findings: usize,
    /// Missing class directories and directory-walk errors encountered while scanning.
    #[serde(default)]
    pub scan_errors: Vec<String>,
    pub incremental_exit_code: i32,
    pub clean_exit_code: i32,
    pub class_dirs_inspected: Vec<String>,
    pub classes_compared: usize,
    pub exact_raw_matches: usize,
    pub cp_reordered_identical_count: usize,
    pub findings: Vec<IcDiscrepancy>,
    pub truncated: bool,
    pub remediations: Vec<String>,
    pub summary: String,
}

// ---------------------------------------------------------------------------
// JVMS Byte Reader & MUTF-8 Decoder
// ---------------------------------------------------------------------------

struct ClassCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ClassCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Result<u8> {
        if self.pos >= self.data.len() {
            bail!("unexpected EOF reading u8 at offset {}", self.pos);
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_u16(&mut self) -> Result<u16> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_i32(&mut self) -> Result<i32> {
        let bytes = self.read_bytes(4)?;
        Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_i64(&mut self) -> Result<i64> {
        let bytes = self.read_bytes(8)?;
        Ok(i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let bytes = self.read_bytes(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("integer overflow advancing cursor by {len}"))?;
        if end > self.data.len() {
            bail!(
                "unexpected EOF: wanted {} bytes at offset {}, only {} remaining",
                len,
                self.pos,
                self.remaining()
            );
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<()> {
        let _ = self.read_bytes(len)?;
        Ok(())
    }
}

/// Decode JVMS Modified UTF-8 (handles `0xC0 0x80` NUL and supplementary UTF-16 surrogate pairs).
fn decode_mutf8(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            out.push(b0 as char);
            i += 1;
        } else if (b0 & 0xE0) == 0xC0 {
            if i + 1 < bytes.len() && (bytes[i + 1] & 0xC0) == 0x80 {
                let code = (((b0 & 0x1F) as u32) << 6) | ((bytes[i + 1] & 0x3F) as u32);
                out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                i += 2;
            } else {
                out.push(char::REPLACEMENT_CHARACTER);
                i += 1;
            }
        } else if (b0 & 0xF0) == 0xE0 {
            if i + 2 < bytes.len()
                && (bytes[i + 1] & 0xC0) == 0x80
                && (bytes[i + 2] & 0xC0) == 0x80
            {
                let unit = (((b0 & 0x0F) as u16) << 12)
                    | (((bytes[i + 1] & 0x3F) as u16) << 6)
                    | ((bytes[i + 2] & 0x3F) as u16);
                // Check for a 6-byte supplementary surrogate pair.
                if (0xD800..=0xDBFF).contains(&unit)
                    && i + 5 < bytes.len()
                    && (bytes[i + 3] & 0xF0) == 0xE0
                    && (bytes[i + 4] & 0xC0) == 0x80
                    && (bytes[i + 5] & 0xC0) == 0x80
                {
                    let lo = (((bytes[i + 3] & 0x0F) as u16) << 12)
                        | (((bytes[i + 4] & 0x3F) as u16) << 6)
                        | ((bytes[i + 5] & 0x3F) as u16);
                    if (0xDC00..=0xDFFF).contains(&lo) {
                        let cp = 0x10000 + ((((unit as u32) - 0xD800) << 10) | ((lo as u32) - 0xDC00));
                        out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
                        i += 6;
                        continue;
                    }
                }
                out.push(char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER));
                i += 3;
            } else {
                out.push(char::REPLACEMENT_CHARACTER);
                i += 1;
            }
        } else {
            out.push(char::REPLACEMENT_CHARACTER);
            i += 1;
        }
    }
    out
}

#[derive(Clone, Debug)]
struct Mutf8String {
    display: String,
    raw: Vec<u8>,
}

impl Mutf8String {
    fn from_mutf8(bytes: &[u8]) -> Self {
        Self {
            display: decode_mutf8(bytes),
            raw: bytes.to_vec(),
        }
    }

    fn is_lossless_display(&self) -> bool {
        !self.raw.contains(&0)
            && std::str::from_utf8(&self.raw).is_ok_and(|s| s == self.display)
    }

    fn canonical_debug(&self) -> String {
        if self.is_lossless_display() {
            format!("{:?}", self.display)
        } else {
            format!("mutf8:{}:{:?}", hex::encode(&self.raw), self.display)
        }
    }

    fn hash_token(&self) -> String {
        if self.is_lossless_display() {
            self.display.clone()
        } else {
            // `\0` never appears when `is_lossless_display()` holds, so this cannot collide.
            format!("\0mutf8:{}", hex::encode(&self.raw))
        }
    }
}

// ---------------------------------------------------------------------------
// JVMS Constant Pool & Resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum CpEntry {
    Utf8(Mutf8String),
    Integer(i32),
    Float(u32),
    Long(i64),
    Double(u64),
    Class(u16),
    StringRef(u16),
    Fieldref(u16, u16),
    Methodref(u16, u16),
    InterfaceMethodref(u16, u16),
    NameAndType(u16, u16),
    MethodHandle(u8, u16),
    MethodType(u16),
    Dynamic(u16, u16),
    InvokeDynamic(u16, u16),
    Module(u16),
    Package(u16),
}

impl CpEntry {
    const fn jvms_tag(&self) -> u8 {
        match self {
            Self::Utf8(_) => 1,
            Self::Integer(_) => 3,
            Self::Float(_) => 4,
            Self::Long(_) => 5,
            Self::Double(_) => 6,
            Self::Class(_) => 7,
            Self::StringRef(_) => 8,
            Self::Fieldref(_, _) => 9,
            Self::Methodref(_, _) => 10,
            Self::InterfaceMethodref(_, _) => 11,
            Self::NameAndType(_, _) => 12,
            Self::MethodHandle(_, _) => 15,
            Self::MethodType(_) => 16,
            Self::Dynamic(_, _) => 17,
            Self::InvokeDynamic(_, _) => 18,
            Self::Module(_) => 19,
            Self::Package(_) => 20,
        }
    }
}

struct ConstantPool {
    entries: Vec<Option<CpEntry>>,
}

impl ConstantPool {
    fn parse(cursor: &mut ClassCursor<'_>) -> Result<Self> {
        let count = cursor.read_u16()? as usize;
        if count == 0 {
            bail!("constant_pool_count cannot be 0");
        }
        let mut entries = vec![None; count];
        let mut idx = 1usize;
        while idx < count {
            let tag = cursor.read_u8()?;
            let entry = match tag {
                1 => {
                    let len = cursor.read_u16()? as usize;
                    let bytes = cursor.read_bytes(len)?;
                    CpEntry::Utf8(Mutf8String::from_mutf8(bytes))
                }
                3 => CpEntry::Integer(cursor.read_i32()?),
                4 => CpEntry::Float(cursor.read_u32()?),
                5 => CpEntry::Long(cursor.read_i64()?),
                6 => CpEntry::Double(cursor.read_u64()?),
                7 => CpEntry::Class(cursor.read_u16()?),
                8 => CpEntry::StringRef(cursor.read_u16()?),
                9 => CpEntry::Fieldref(cursor.read_u16()?, cursor.read_u16()?),
                10 => CpEntry::Methodref(cursor.read_u16()?, cursor.read_u16()?),
                11 => CpEntry::InterfaceMethodref(cursor.read_u16()?, cursor.read_u16()?),
                12 => CpEntry::NameAndType(cursor.read_u16()?, cursor.read_u16()?),
                15 => CpEntry::MethodHandle(cursor.read_u8()?, cursor.read_u16()?),
                16 => CpEntry::MethodType(cursor.read_u16()?),
                17 => CpEntry::Dynamic(cursor.read_u16()?, cursor.read_u16()?),
                18 => CpEntry::InvokeDynamic(cursor.read_u16()?, cursor.read_u16()?),
                19 => CpEntry::Module(cursor.read_u16()?),
                20 => CpEntry::Package(cursor.read_u16()?),
                other => bail!("unsupported constant pool tag {other} at CP index {idx}"),
            };
            let is_wide = matches!(entry, CpEntry::Long(_) | CpEntry::Double(_));
            entries[idx] = Some(entry);
            if is_wide {
                if idx + 1 >= count {
                    bail!("wide constant pool entry at index {idx} overflows constant_pool_count {count}");
                }
                idx += 2;
            } else {
                idx += 1;
            }
        }
        Ok(Self { entries })
    }

    fn get(&self, index: u16) -> Result<&CpEntry> {
        if index == 0 {
            bail!("invalid constant pool index 0");
        }
        self.entries
            .get(index as usize)
            .and_then(|opt| opt.as_ref())
            .ok_or_else(|| anyhow::anyhow!("constant pool index #{index} is empty or out of bounds"))
    }

    fn resolve_utf8_entry(&self, index: u16) -> Result<&Mutf8String> {
        match self.get(index)? {
            CpEntry::Utf8(s) => Ok(s),
            other => bail!("expected CONSTANT_Utf8 at #{index}, found {other:?}"),
        }
    }

    fn resolve_utf8(&self, index: u16) -> Result<&str> {
        Ok(self.resolve_utf8_entry(index)?.display.as_str())
    }

    fn resolve_utf8_hash_token(&self, index: u16) -> Result<String> {
        Ok(self.resolve_utf8_entry(index)?.hash_token())
    }

    fn resolve_class_name(&self, index: u16) -> Result<String> {
        match self.get(index)? {
            CpEntry::Class(name_idx) => Ok(self.resolve_utf8(*name_idx)?.to_string()),
            other => bail!("expected CONSTANT_Class at #{index}, found {other:?}"),
        }
    }

    fn resolve_class_hash_token(&self, index: u16) -> Result<String> {
        match self.get(index)? {
            CpEntry::Class(name_idx) => self.resolve_utf8_hash_token(*name_idx),
            other => bail!("expected CONSTANT_Class at #{index}, found {other:?}"),
        }
    }

    fn resolve_class_utf8_entry(&self, index: u16) -> Result<&Mutf8String> {
        match self.get(index)? {
            CpEntry::Class(name_idx) => self.resolve_utf8_entry(*name_idx),
            other => bail!("expected CONSTANT_Class at #{index}, found {other:?}"),
        }
    }

    fn resolve_name_and_type(&self, index: u16) -> Result<(String, String)> {
        match self.get(index)? {
            CpEntry::NameAndType(name_idx, desc_idx) => Ok((
                self.resolve_utf8(*name_idx)?.to_string(),
                self.resolve_utf8(*desc_idx)?.to_string(),
            )),
            other => bail!("expected CONSTANT_NameAndType at #{index}, found {other:?}"),
        }
    }

    fn resolve_name_and_type_hash_tokens(&self, index: u16) -> Result<(String, String)> {
        match self.get(index)? {
            CpEntry::NameAndType(name_idx, desc_idx) => Ok((
                self.resolve_utf8_hash_token(*name_idx)?,
                self.resolve_utf8_hash_token(*desc_idx)?,
            )),
            other => bail!("expected CONSTANT_NameAndType at #{index}, found {other:?}"),
        }
    }

    fn resolve_name_and_type_entries(&self, index: u16) -> Result<(&Mutf8String, &Mutf8String)> {
        match self.get(index)? {
            CpEntry::NameAndType(name_idx, desc_idx) => Ok((
                self.resolve_utf8_entry(*name_idx)?,
                self.resolve_utf8_entry(*desc_idx)?,
            )),
            other => bail!("expected CONSTANT_NameAndType at #{index}, found {other:?}"),
        }
    }

    fn resolve_module_name(&self, index: u16) -> Result<String> {
        match self.get(index)? {
            CpEntry::Module(name_idx) => Ok(self.resolve_utf8(*name_idx)?.to_string()),
            other => bail!("expected CONSTANT_Module at #{index}, found {other:?}"),
        }
    }

    fn resolve_package_name(&self, index: u16) -> Result<String> {
        match self.get(index)? {
            CpEntry::Package(name_idx) => Ok(self.resolve_utf8(*name_idx)?.to_string()),
            other => bail!("expected CONSTANT_Package at #{index}, found {other:?}"),
        }
    }

    fn resolve_canonical(&self, index: u16) -> Result<String> {
        self.resolve_canonical_depth(index, 0)
    }

    fn resolve_canonical_depth(&self, index: u16, depth: usize) -> Result<String> {
        if depth > MAX_CP_RESOLVE_DEPTH {
            bail!("constant pool resolution exceeded max depth at #{index}");
        }
        match self.get(index)? {
            CpEntry::Utf8(s) => Ok(format!("Utf8:{}", s.canonical_debug())),
            CpEntry::Integer(v) => Ok(format!("Int:{v}")),
            CpEntry::Float(bits) => Ok(format!("Float:{:?}(0x{bits:08x})", f32::from_bits(*bits))),
            CpEntry::Long(v) => Ok(format!("Long:{v}")),
            CpEntry::Double(bits) => {
                Ok(format!("Double:{:?}(0x{bits:016x})", f64::from_bits(*bits)))
            }
            CpEntry::Class(name_idx) => {
                let name = self.resolve_utf8_entry(*name_idx)?;
                Ok(format!("Class:{}", name.canonical_debug()))
            }
            CpEntry::StringRef(str_idx) => {
                let s = self.resolve_utf8_entry(*str_idx)?;
                Ok(format!("Str:{}", s.canonical_debug()))
            }
            CpEntry::Fieldref(class_idx, nat_idx) => {
                let cls = self.resolve_class_hash_token(*class_idx)?;
                let (name, desc) = self.resolve_name_and_type_hash_tokens(*nat_idx)?;
                Ok(format!("Fieldref:{cls}.{name}:{desc}"))
            }
            CpEntry::Methodref(class_idx, nat_idx) => {
                let cls = self.resolve_class_hash_token(*class_idx)?;
                let (name, desc) = self.resolve_name_and_type_hash_tokens(*nat_idx)?;
                Ok(format!("Methodref:{cls}.{name}:{desc}"))
            }
            CpEntry::InterfaceMethodref(class_idx, nat_idx) => {
                let cls = self.resolve_class_hash_token(*class_idx)?;
                let (name, desc) = self.resolve_name_and_type_hash_tokens(*nat_idx)?;
                Ok(format!("InterfaceMethodref:{cls}.{name}:{desc}"))
            }
            CpEntry::NameAndType(name_idx, desc_idx) => {
                let name = self.resolve_utf8_hash_token(*name_idx)?;
                let desc = self.resolve_utf8_hash_token(*desc_idx)?;
                Ok(format!("NameAndType:{name}:{desc}"))
            }
            CpEntry::MethodHandle(kind, ref_idx) => {
                let target = self.resolve_canonical_depth(*ref_idx, depth + 1)?;
                Ok(format!("MethodHandle:{kind}:{target}"))
            }
            CpEntry::MethodType(desc_idx) => {
                let desc = self.resolve_utf8_hash_token(*desc_idx)?;
                Ok(format!("MethodType:{desc}"))
            }
            CpEntry::Dynamic(bsm_idx, _) | CpEntry::InvokeDynamic(bsm_idx, _) => {
                bail!(
                    "bootstrap method index #{bsm_idx} referenced without BootstrapMethods context"
                )
            }
            CpEntry::Module(name_idx) => {
                let name = self.resolve_utf8_hash_token(*name_idx)?;
                Ok(format!("Module:{name}"))
            }
            CpEntry::Package(name_idx) => {
                let name = self.resolve_utf8_hash_token(*name_idx)?;
                Ok(format!("Package:{name}"))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// JVMS Attributes, Annotations, and Bytecode Canonicalizer
// ---------------------------------------------------------------------------

struct RawCodeAttr {
    max_stack: u16,
    max_locals: u16,
    code: Vec<u8>,
    exception_table: Vec<RawExceptionHandler>,
    stack_map_table: Option<Vec<u8>>,
    visible_type_annotations: Option<Vec<u8>>,
    invisible_type_annotations: Option<Vec<u8>>,
}

struct RawExceptionHandler {
    start_pc: u16,
    end_pc: u16,
    handler_pc: u16,
    catch_type_idx: u16,
}

struct RawField {
    canonical: CanonicalField,
    hash_name: String,
    hash_descriptor: String,
    hash_signature: Option<String>,
}

struct RawMethod {
    access_flags: u16,
    name: String,
    descriptor: String,
    hash_name: String,
    hash_descriptor: String,
    signature: Option<String>,
    hash_signature: Option<String>,
    exceptions: Vec<String>,
    hash_exceptions: Vec<String>,
    raw_code: Option<RawCodeAttr>,
    parameters: Vec<CanonicalMethodParameter>,
    parameter_hash_names: Vec<Option<String>>,
    visible_annotations: Vec<String>,
    invisible_annotations: Vec<String>,
    visible_parameter_annotations: Vec<Vec<String>>,
    invisible_parameter_annotations: Vec<Vec<String>>,
    visible_type_annotations: Vec<String>,
    invisible_type_annotations: Vec<String>,
    annotation_default: Option<String>,
}

struct RawBootstrapMethod {
    method_handle_idx: u16,
    arg_indices: Vec<u16>,
}

struct CanonicalModuleAttr {
    module_name: String,
    module_flags: u16,
    module_version: Option<String>,
    requires: Vec<(String, u16, Option<String>)>,
    exports: Vec<(String, u16, Vec<String>)>,
    opens: Vec<(String, u16, Vec<String>)>,
    uses: Vec<String>,
    provides: Vec<(String, Vec<String>)>,
}

#[derive(Default)]
struct ClassAttributes {
    signature: Option<String>,
    permitted_subclasses: Vec<String>,
    record_components: Option<Vec<String>>,
    enclosing_method: Option<(String, Option<(String, String)>)>,
    hash_enclosing_method: Option<(String, Option<(String, String)>)>,
    nest_host: Option<String>,
    nest_members: Vec<String>,
    inner_classes: Vec<(String, String, String, u16)>,
    visible_annotations: Vec<String>,
    invisible_annotations: Vec<String>,
    visible_type_annotations: Vec<String>,
    invisible_type_annotations: Vec<String>,
    module_attr: Option<CanonicalModuleAttr>,
    module_packages: Vec<String>,
    module_main_class: Option<String>,
    kotlin_metadata_pairs: Option<Vec<(String, String)>>,
    has_scala_sig: bool,
    scala_attr_digests: Vec<(String, String)>,
    raw_bootstrap_methods: Vec<RawBootstrapMethod>,
    has_synthetic_attr: bool,
}

fn feed_str(hasher: &mut Sha256, s: &str) {
    hasher.update((s.len() as u32).to_be_bytes());
    hasher.update(s.as_bytes());
}

fn feed_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    hasher.update(len.to_be_bytes());
    hasher.update(bytes);
}

fn feed_opt_str(hasher: &mut Sha256, s: Option<&str>) {
    match s {
        Some(val) => {
            hasher.update([1]);
            feed_str(hasher, val);
        }
        None => hasher.update([0]),
    }
}

fn feed_str_slice(hasher: &mut Sha256, items: &[String]) {
    hasher.update((items.len() as u32).to_be_bytes());
    for item in items {
        feed_str(hasher, item);
    }
}

fn format_sha256(hasher: Sha256) -> String {
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn format_canonical_annotation(type_desc: &str, pairs: &[(String, String)]) -> String {
    let pair_strs: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("@{type_desc}({})", pair_strs.join(","))
}

fn parse_element_value(
    cursor: &mut ClassCursor<'_>,
    cp: &ConstantPool,
    depth: usize,
) -> Result<String> {
    if depth > MAX_ANNOTATION_DEPTH {
        bail!("annotation element_value nesting exceeded {MAX_ANNOTATION_DEPTH}");
    }
    let tag = cursor.read_u8()? as char;
    match tag {
        'B' | 'C' | 'D' | 'F' | 'I' | 'J' | 'S' | 'Z' | 's' => {
            let idx = cursor.read_u16()?;
            let resolved = cp.resolve_canonical(idx)?;
            Ok(format!("{tag}:{resolved}"))
        }
        'e' => {
            let type_idx = cursor.read_u16()?;
            let const_idx = cursor.read_u16()?;
            let type_name = cp.resolve_utf8(type_idx)?;
            let const_name = cp.resolve_utf8(const_idx)?;
            Ok(format!("e:{type_name}.{const_name}"))
        }
        'c' => {
            let class_info_idx = cursor.read_u16()?;
            let desc = cp.resolve_utf8(class_info_idx)?;
            Ok(format!("c:{desc}"))
        }
        '@' => {
            let (ann_type, pairs) = parse_annotation(cursor, cp, depth + 1)?;
            Ok(format_canonical_annotation(&ann_type, &pairs))
        }
        '[' => {
            let num_values = cursor.read_u16()? as usize;
            let mut items = Vec::with_capacity(num_values);
            for _ in 0..num_values {
                items.push(parse_element_value(cursor, cp, depth + 1)?);
            }
            Ok(format!("[{}]", items.join(",")))
        }
        other => bail!("invalid JVMS annotation element_value tag '{other}'"),
    }
}

fn parse_annotation(
    cursor: &mut ClassCursor<'_>,
    cp: &ConstantPool,
    depth: usize,
) -> Result<(String, Vec<(String, String)>)> {
    if depth > MAX_ANNOTATION_DEPTH {
        bail!("annotation nesting exceeded {MAX_ANNOTATION_DEPTH}");
    }
    let type_idx = cursor.read_u16()?;
    let type_desc = cp.resolve_utf8(type_idx)?.to_string();
    let num_pairs = cursor.read_u16()? as usize;
    let mut pairs = Vec::with_capacity(num_pairs);
    for _ in 0..num_pairs {
        let name_idx = cursor.read_u16()?;
        let name = cp.resolve_utf8(name_idx)?.to_string();
        let value = parse_element_value(cursor, cp, depth + 1)?;
        pairs.push((name, value));
    }
    pairs.sort();
    Ok((type_desc, pairs))
}

fn parse_annotations_attr(
    payload: &[u8],
    cp: &ConstantPool,
    out: &mut Vec<String>,
    mut kotlin_metadata: Option<&mut Option<Vec<(String, String)>>>,
) -> Result<()> {
    let mut cursor = ClassCursor::new(payload);
    let num_annotations = cursor.read_u16()? as usize;
    for _ in 0..num_annotations {
        let (type_desc, pairs) = parse_annotation(&mut cursor, cp, 0)?;
        if type_desc == "Lkotlin/Metadata;" {
            if let Some(km) = kotlin_metadata.as_deref_mut() {
                *km = Some(pairs.clone());
            }
        }
        out.push(format_canonical_annotation(&type_desc, &pairs));
    }
    Ok(())
}

fn parse_parameter_annotations_attr(
    payload: &[u8],
    cp: &ConstantPool,
) -> Result<Vec<Vec<String>>> {
    let mut cursor = ClassCursor::new(payload);
    let num_parameters = cursor.read_u8()? as usize;
    let mut params = Vec::with_capacity(num_parameters);
    for _ in 0..num_parameters {
        let num_annotations = cursor.read_u16()? as usize;
        let mut anns = Vec::with_capacity(num_annotations);
        for _ in 0..num_annotations {
            let (type_desc, pairs) = parse_annotation(&mut cursor, cp, 0)?;
            anns.push(format_canonical_annotation(&type_desc, &pairs));
        }
        anns.sort();
        params.push(anns);
    }
    Ok(params)
}

fn parse_type_annotations_attr(
    payload: &[u8],
    cp: &ConstantPool,
    out: &mut Vec<String>,
) -> Result<()> {
    parse_type_annotations_attr_with_bci(payload, cp, None, out)
}

fn parse_type_annotations_attr_with_bci(
    payload: &[u8],
    cp: &ConstantPool,
    bci_to_idx: Option<&[Option<usize>]>,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut cursor = ClassCursor::new(payload);
    let num_annotations = cursor.read_u16()? as usize;
    for _ in 0..num_annotations {
        let target_type = cursor.read_u8()?;
        let target_info = match target_type {
            0x00 | 0x01 => format!("tp({})", cursor.read_u8()?),
            0x10 => format!("super({})", cursor.read_u16()?),
            0x11 | 0x12 => format!("bound({},{})", cursor.read_u8()?, cursor.read_u8()?),
            0x13..=0x15 => "empty".to_string(),
            0x16 => format!("param({})", cursor.read_u8()?),
            0x17 => format!("throws({})", cursor.read_u16()?),
            0x40 | 0x41 => {
                let table_len = cursor.read_u16()? as usize;
                let mut entries = Vec::with_capacity(table_len);
                for _ in 0..table_len {
                    let start_pc = cursor.read_u16()?;
                    let length = cursor.read_u16()?;
                    let index = cursor.read_u16()?;
                    match bci_to_idx {
                        Some(map) => {
                            let start_tok = canonical_bci_token(map, start_pc as isize, false);
                            let end_tok = canonical_bci_token(
                                map,
                                start_pc as isize + length as isize,
                                true,
                            );
                            entries.push(format!("{start_tok}..{end_tok}:{index}"));
                        }
                        None => entries.push(format!("{start_pc}:{length}:{index}")),
                    }
                }
                format!("localvar([{}])", entries.join(","))
            }
            0x42 => format!("catch({})", cursor.read_u16()?),
            0x43..=0x46 => {
                let offset = cursor.read_u16()?;
                match bci_to_idx {
                    Some(map) => format!("offset({})", canonical_bci_token(map, offset as isize, false)),
                    None => format!("offset({offset})"),
                }
            }
            0x47..=0x4b => {
                let offset = cursor.read_u16()?;
                let type_arg = cursor.read_u8()?;
                match bci_to_idx {
                    Some(map) => format!(
                        "typearg({},{type_arg})",
                        canonical_bci_token(map, offset as isize, false)
                    ),
                    None => format!("typearg({offset},{type_arg})"),
                }
            }
            other => bail!("invalid JVMS type_annotation target_type 0x{other:02x}"),
        };
        let path_length = cursor.read_u8()? as usize;
        let mut path_parts = Vec::with_capacity(path_length);
        for _ in 0..path_length {
            path_parts.push(format!("{}:{}", cursor.read_u8()?, cursor.read_u8()?));
        }
        let (type_desc, pairs) = parse_annotation(&mut cursor, cp, 0)?;
        let ann = format_canonical_annotation(&type_desc, &pairs);
        out.push(format!(
            "0x{target_type:02x}:{target_info}:[{}]:{ann}",
            path_parts.join(",")
        ));
    }
    if cursor.remaining() != 0 {
        bail!(
            "trailing {} byte(s) in TypeAnnotations attribute",
            cursor.remaining()
        );
    }
    Ok(())
}

fn parse_module_attr(payload: &[u8], cp: &ConstantPool) -> Result<CanonicalModuleAttr> {
    let mut cursor = ClassCursor::new(payload);
    let module_name = cp.resolve_module_name(cursor.read_u16()?)?;
    let module_flags = cursor.read_u16()?;
    let module_version_idx = cursor.read_u16()?;
    let module_version = if module_version_idx == 0 {
        None
    } else {
        Some(cp.resolve_utf8(module_version_idx)?.to_string())
    };

    let requires_count = cursor.read_u16()? as usize;
    let mut requires = Vec::with_capacity(requires_count);
    for _ in 0..requires_count {
        let req_mod = cp.resolve_module_name(cursor.read_u16()?)?;
        let req_flags = cursor.read_u16()?;
        let req_ver_idx = cursor.read_u16()?;
        let req_ver = if req_ver_idx == 0 {
            None
        } else {
            Some(cp.resolve_utf8(req_ver_idx)?.to_string())
        };
        requires.push((req_mod, req_flags, req_ver));
    }
    requires.sort();

    let exports_count = cursor.read_u16()? as usize;
    let mut exports = Vec::with_capacity(exports_count);
    for _ in 0..exports_count {
        let pkg = cp.resolve_package_name(cursor.read_u16()?)?;
        let flags = cursor.read_u16()?;
        let to_count = cursor.read_u16()? as usize;
        let mut to_mods = Vec::with_capacity(to_count);
        for _ in 0..to_count {
            to_mods.push(cp.resolve_module_name(cursor.read_u16()?)?);
        }
        to_mods.sort();
        exports.push((pkg, flags, to_mods));
    }
    exports.sort();

    let opens_count = cursor.read_u16()? as usize;
    let mut opens = Vec::with_capacity(opens_count);
    for _ in 0..opens_count {
        let pkg = cp.resolve_package_name(cursor.read_u16()?)?;
        let flags = cursor.read_u16()?;
        let to_count = cursor.read_u16()? as usize;
        let mut to_mods = Vec::with_capacity(to_count);
        for _ in 0..to_count {
            to_mods.push(cp.resolve_module_name(cursor.read_u16()?)?);
        }
        to_mods.sort();
        opens.push((pkg, flags, to_mods));
    }
    opens.sort();

    let uses_count = cursor.read_u16()? as usize;
    let mut uses = Vec::with_capacity(uses_count);
    for _ in 0..uses_count {
        uses.push(cp.resolve_class_name(cursor.read_u16()?)?);
    }
    uses.sort();

    let provides_count = cursor.read_u16()? as usize;
    let mut provides = Vec::with_capacity(provides_count);
    for _ in 0..provides_count {
        let svc = cp.resolve_class_name(cursor.read_u16()?)?;
        let with_count = cursor.read_u16()? as usize;
        let mut with_classes = Vec::with_capacity(with_count);
        for _ in 0..with_count {
            with_classes.push(cp.resolve_class_name(cursor.read_u16()?)?);
        }
        // Preserve declaration order of `with` implementations (ServiceLoader iteration order).
        provides.push((svc, with_classes));
    }
    provides.sort();

    Ok(CanonicalModuleAttr {
        module_name,
        module_flags,
        module_version,
        requires,
        exports,
        opens,
        uses,
        provides,
    })
}

fn parse_raw_code_attr(payload: &[u8], cp: &ConstantPool) -> Result<RawCodeAttr> {
    let mut cursor = ClassCursor::new(payload);
    let max_stack = cursor.read_u16()?;
    let max_locals = cursor.read_u16()?;
    let code_len = cursor.read_u32()? as usize;
    let code = cursor.read_bytes(code_len)?.to_vec();
    let ex_len = cursor.read_u16()? as usize;
    let mut exception_table = Vec::with_capacity(ex_len);
    for _ in 0..ex_len {
        exception_table.push(RawExceptionHandler {
            start_pc: cursor.read_u16()?,
            end_pc: cursor.read_u16()?,
            handler_pc: cursor.read_u16()?,
            catch_type_idx: cursor.read_u16()?,
        });
    }
    // Debug/line sub-attributes (LineNumberTable, LocalVariableTable, LocalVariableTypeTable)
    // remain ignored, while StackMapTable and code-level type annotations are captured and
    // symbolically canonicalized.
    let attr_count = cursor.read_u16()? as usize;
    let mut stack_map_table: Option<Vec<u8>> = None;
    let mut visible_type_annotations: Option<Vec<u8>> = None;
    let mut invisible_type_annotations: Option<Vec<u8>> = None;
    for _ in 0..attr_count {
        let name_idx = cursor.read_u16()?;
        let len = cursor.read_u32()? as usize;
        let sub_payload = cursor.read_bytes(len)?;
        match cp.resolve_utf8(name_idx)? {
            "StackMapTable" => {
                if stack_map_table.is_some() {
                    bail!("duplicate StackMapTable sub-attribute in Code attribute");
                }
                stack_map_table = Some(sub_payload.to_vec());
            }
            "RuntimeVisibleTypeAnnotations" => {
                if visible_type_annotations.is_some() {
                    bail!("duplicate RuntimeVisibleTypeAnnotations sub-attribute in Code attribute");
                }
                visible_type_annotations = Some(sub_payload.to_vec());
            }
            "RuntimeInvisibleTypeAnnotations" => {
                if invisible_type_annotations.is_some() {
                    bail!("duplicate RuntimeInvisibleTypeAnnotations sub-attribute in Code attribute");
                }
                invisible_type_annotations = Some(sub_payload.to_vec());
            }
            _ => {}
        }
    }
    Ok(RawCodeAttr {
        max_stack,
        max_locals,
        code,
        exception_table,
        stack_map_table,
        visible_type_annotations,
        invisible_type_annotations,
    })
}

fn canonical_bci_index(
    bci_to_idx: &[Option<usize>],
    bci: isize,
    allow_end: bool,
) -> Option<usize> {
    if bci < 0 {
        return None;
    }
    let u = bci as usize;
    let limit = if allow_end {
        bci_to_idx.len()
    } else {
        bci_to_idx.len().saturating_sub(1)
    };
    if u < limit {
        bci_to_idx[u]
    } else {
        None
    }
}

fn canonical_bci_token(
    bci_to_idx: &[Option<usize>],
    bci: isize,
    allow_end: bool,
) -> String {
    match canonical_bci_index(bci_to_idx, bci, allow_end) {
        Some(insn_idx) => format!("insn:{insn_idx}"),
        None => format!("bci:{bci}"),
    }
}

fn feed_canonical_bci(
    hasher: &mut Sha256,
    bci_to_idx: &[Option<usize>],
    bci: isize,
    allow_end: bool,
) {
    match canonical_bci_index(bci_to_idx, bci, allow_end) {
        Some(insn_idx) => {
            hasher.update([1u8]);
            hasher.update((insn_idx as u32).to_be_bytes());
        }
        None => {
            hasher.update([0u8]);
            hasher.update((bci as i64).to_be_bytes());
        }
    }
}

fn feed_verification_type_info(
    hasher: &mut Sha256,
    cursor: &mut ClassCursor<'_>,
    cp: &ConstantPool,
    bci_to_idx: &[Option<usize>],
) -> Result<()> {
    let tag = cursor.read_u8()?;
    hasher.update([tag]);
    match tag {
        // ITEM_Top, ITEM_Integer, ITEM_Float, ITEM_Double, ITEM_Long, ITEM_Null, ITEM_UninitializedThis
        0..=6 => Ok(()),
        // ITEM_Object: resolve CONSTANT_Class_info symbolically across CP reordering.
        7 => {
            let cp_idx = cursor.read_u16()?;
            let cls_name = cp.resolve_class_hash_token(cp_idx)?;
            feed_str(hasher, &cls_name);
            Ok(())
        }
        // ITEM_Uninitialized: u2 BCI offset of the `new` instruction, canonicalized to instruction index.
        8 => {
            let offset = cursor.read_u16()?;
            feed_canonical_bci(hasher, bci_to_idx, offset as isize, false);
            Ok(())
        }
        other => bail!("invalid StackMapTable verification_type_info tag {other}"),
    }
}

fn feed_canonical_stack_map_table(
    hasher: &mut Sha256,
    payload: &[u8],
    cp: &ConstantPool,
    bci_to_idx: &[Option<usize>],
) -> Result<()> {
    let mut cursor = ClassCursor::new(payload);
    let num_entries = cursor.read_u16()?;
    hasher.update(num_entries.to_be_bytes());
    let mut prev_bci: Option<isize> = None;
    for _ in 0..num_entries {
        let frame_type = cursor.read_u8()?;
        let (canonical_kind, offset_delta) = match frame_type {
            0..=63 => (0u8, u16::from(frame_type)),
            64..=127 => (1u8, u16::from(frame_type - 64)),
            128..=246 => bail!("reserved StackMapTable frame_type {frame_type}"),
            247 => (1u8, cursor.read_u16()?),
            248..=250 => (frame_type, cursor.read_u16()?),
            251 => (0u8, cursor.read_u16()?),
            252..=254 => (frame_type, cursor.read_u16()?),
            255 => (255u8, cursor.read_u16()?),
        };
        let frame_bci = match prev_bci {
            None => offset_delta as isize,
            Some(prev) => prev + 1 + offset_delta as isize,
        };
        prev_bci = Some(frame_bci);
        hasher.update([canonical_kind]);
        feed_canonical_bci(hasher, bci_to_idx, frame_bci, false);

        match frame_type {
            0..=63 | 248..=251 => {}
            64..=127 | 247 => {
                feed_verification_type_info(hasher, &mut cursor, cp, bci_to_idx)?;
            }
            252..=254 => {
                let k = usize::from(frame_type - 251);
                for _ in 0..k {
                    feed_verification_type_info(hasher, &mut cursor, cp, bci_to_idx)?;
                }
            }
            255 => {
                let num_locals = cursor.read_u16()?;
                hasher.update(num_locals.to_be_bytes());
                for _ in 0..num_locals {
                    feed_verification_type_info(hasher, &mut cursor, cp, bci_to_idx)?;
                }
                let num_stack = cursor.read_u16()?;
                hasher.update(num_stack.to_be_bytes());
                for _ in 0..num_stack {
                    feed_verification_type_info(hasher, &mut cursor, cp, bci_to_idx)?;
                }
            }
            128..=246 => unreachable!(),
        }
    }
    if cursor.remaining() != 0 {
        bail!(
            "trailing {} byte(s) in StackMapTable attribute",
            cursor.remaining()
        );
    }
    Ok(())
}

enum DecodedInsnKind {
    NoOperand,
    OneByte(u8),
    TwoBytes([u8; 2]),
    CpIndex(u16),
    CpInvokeTail(u16, [u8; 2]),
    MultiANewArray(u16, u8),
    Branch(isize),
    TableSwitch {
        default_bci: isize,
        low: i32,
        high: i32,
        targets: Vec<isize>,
    },
    LookupSwitch {
        default_bci: isize,
        pairs: Vec<(i32, isize)>,
    },
    Wide {
        sub: u8,
        operands: Vec<u8>,
    },
}

struct DecodedInsn {
    canonical_op: u8,
    kind: DecodedInsnKind,
}

fn parse_code_instructions(code: &[u8]) -> Result<(Vec<DecodedInsn>, Vec<Option<usize>>)> {
    let mut insns = Vec::new();
    let mut bci_to_idx = vec![None; code.len() + 1];
    let mut pc = 0usize;

    while pc < code.len() {
        bci_to_idx[pc] = Some(insns.len());
        let op = code[pc];
        let (canonical_op, kind, next_pc) = match op {
            // 1-byte zero-operand opcodes
            0x00..=0x0f
            | 0x1a..=0x35
            | 0x3b..=0x83
            | 0x85..=0x98
            | 0xac..=0xb1
            | 0xbe
            | 0xbf
            | 0xc2
            | 0xc3
            | 0xca
            | 0xfe
            | 0xff => (op, DecodedInsnKind::NoOperand, pc + 1),
            // 2-byte non-CP opcodes: bipush, iload..aload, istore..astore, ret, newarray
            0x10 | 0x15..=0x19 | 0x36..=0x3a | 0xa9 | 0xbc => {
                let operand = *code
                    .get(pc + 1)
                    .ok_or_else(|| anyhow::anyhow!("truncated opcode 0x{op:02x} at pc {pc}"))?;
                (op, DecodedInsnKind::OneByte(operand), pc + 2)
            }
            // ldc (u8 CP index) -> normalized to 0x12
            0x12 => {
                let idx = *code
                    .get(pc + 1)
                    .ok_or_else(|| anyhow::anyhow!("truncated ldc at pc {pc}"))?;
                (0x12, DecodedInsnKind::CpIndex(u16::from(idx)), pc + 2)
            }
            // 3-byte u16 CP-referencing opcodes:
            // ldc_w (normalized to 0x12), ldc2_w, getstatic, putstatic, getfield, putfield,
            // invokevirtual, invokespecial, invokestatic, new, anewarray, checkcast, instanceof
            0x13 | 0x14 | 0xb2..=0xb8 | 0xbb | 0xbd | 0xc0 | 0xc1 => {
                let hi = *code
                    .get(pc + 1)
                    .ok_or_else(|| anyhow::anyhow!("truncated CP opcode 0x{op:02x} at pc {pc}"))?;
                let lo = *code
                    .get(pc + 2)
                    .ok_or_else(|| anyhow::anyhow!("truncated CP opcode 0x{op:02x} at pc {pc}"))?;
                let canonical_op = if op == 0x13 { 0x12 } else { op };
                (
                    canonical_op,
                    DecodedInsnKind::CpIndex(u16::from_be_bytes([hi, lo])),
                    pc + 3,
                )
            }
            // 3-byte non-branch, non-CP opcodes: sipush, iinc
            0x11 | 0x84 => {
                let end = pc + 3;
                if end > code.len() {
                    bail!("truncated 3-byte opcode 0x{op:02x} at pc {pc}");
                }
                (
                    op,
                    DecodedInsnKind::TwoBytes([code[pc + 1], code[pc + 2]]),
                    end,
                )
            }
            // 3-byte branch opcodes: if*, goto, jsr, ifnull, ifnonnull
            0x99..=0xa8 | 0xc6 | 0xc7 => {
                let end = pc + 3;
                if end > code.len() {
                    bail!("truncated branch opcode 0x{op:02x} at pc {pc}");
                }
                let offset = i16::from_be_bytes([code[pc + 1], code[pc + 2]]);
                let target_bci = pc as isize + isize::from(offset);
                (op, DecodedInsnKind::Branch(target_bci), end)
            }
            // invokeinterface & invokedynamic (u16 CP index + 2 trailing bytes)
            0xb9 | 0xba => {
                let end = pc + 5;
                if end > code.len() {
                    bail!("truncated 5-byte invoke opcode 0x{op:02x} at pc {pc}");
                }
                let idx = u16::from_be_bytes([code[pc + 1], code[pc + 2]]);
                (
                    op,
                    DecodedInsnKind::CpInvokeTail(idx, [code[pc + 3], code[pc + 4]]),
                    end,
                )
            }
            // multianewarray (u16 CP index + u8 dimensions)
            0xc5 => {
                let end = pc + 4;
                if end > code.len() {
                    bail!("truncated multianewarray at pc {pc}");
                }
                let idx = u16::from_be_bytes([code[pc + 1], code[pc + 2]]);
                (op, DecodedInsnKind::MultiANewArray(idx, code[pc + 3]), end)
            }
            // goto_w, jsr_w (5 bytes; normalized to goto/jsr with canonical instruction target)
            0xc8 | 0xc9 => {
                let end = pc + 5;
                if end > code.len() {
                    bail!("truncated wide branch opcode 0x{op:02x} at pc {pc}");
                }
                let offset =
                    i32::from_be_bytes([code[pc + 1], code[pc + 2], code[pc + 3], code[pc + 4]]);
                let target_bci = pc as isize + offset as isize;
                let canonical_op = if op == 0xc8 { 0xa7 } else { 0xa8 };
                (canonical_op, DecodedInsnKind::Branch(target_bci), end)
            }
            // tableswitch
            0xaa => {
                let pad = (4 - ((pc + 1) % 4)) % 4;
                let base = pc + 1 + pad;
                if base + 12 > code.len() {
                    bail!("truncated tableswitch header at pc {pc}");
                }
                let default_off = i32::from_be_bytes([
                    code[base],
                    code[base + 1],
                    code[base + 2],
                    code[base + 3],
                ]);
                let low = i32::from_be_bytes([
                    code[base + 4],
                    code[base + 5],
                    code[base + 6],
                    code[base + 7],
                ]);
                let high = i32::from_be_bytes([
                    code[base + 8],
                    code[base + 9],
                    code[base + 10],
                    code[base + 11],
                ]);
                if high < low {
                    bail!("invalid tableswitch range {low}..{high} at pc {pc}");
                }
                let count = (high as i64 - low as i64 + 1) as usize;
                let table_bytes = count
                    .checked_mul(4)
                    .ok_or_else(|| anyhow::anyhow!("tableswitch overflow at pc {pc}"))?;
                let end = base
                    .checked_add(12)
                    .and_then(|v| v.checked_add(table_bytes))
                    .ok_or_else(|| anyhow::anyhow!("tableswitch length overflow at pc {pc}"))?;
                if end > code.len() {
                    bail!("truncated tableswitch jump table at pc {pc}");
                }
                let mut targets = Vec::with_capacity(count);
                for i in 0..count {
                    let off_start = base + 12 + i * 4;
                    let off = i32::from_be_bytes([
                        code[off_start],
                        code[off_start + 1],
                        code[off_start + 2],
                        code[off_start + 3],
                    ]);
                    targets.push(pc as isize + off as isize);
                }
                (
                    op,
                    DecodedInsnKind::TableSwitch {
                        default_bci: pc as isize + default_off as isize,
                        low,
                        high,
                        targets,
                    },
                    end,
                )
            }
            // lookupswitch
            0xab => {
                let pad = (4 - ((pc + 1) % 4)) % 4;
                let base = pc + 1 + pad;
                if base + 8 > code.len() {
                    bail!("truncated lookupswitch header at pc {pc}");
                }
                let default_off = i32::from_be_bytes([
                    code[base],
                    code[base + 1],
                    code[base + 2],
                    code[base + 3],
                ]);
                let npairs = i32::from_be_bytes([
                    code[base + 4],
                    code[base + 5],
                    code[base + 6],
                    code[base + 7],
                ]);
                if npairs < 0 {
                    bail!("negative lookupswitch npairs {npairs} at pc {pc}");
                }
                let table_bytes = (npairs as usize)
                    .checked_mul(8)
                    .ok_or_else(|| anyhow::anyhow!("lookupswitch overflow at pc {pc}"))?;
                let end = base
                    .checked_add(8)
                    .and_then(|v| v.checked_add(table_bytes))
                    .ok_or_else(|| anyhow::anyhow!("lookupswitch length overflow at pc {pc}"))?;
                if end > code.len() {
                    bail!("truncated lookupswitch pairs at pc {pc}");
                }
                let mut pairs = Vec::with_capacity(npairs as usize);
                for i in 0..(npairs as usize) {
                    let p_start = base + 8 + i * 8;
                    let key = i32::from_be_bytes([
                        code[p_start],
                        code[p_start + 1],
                        code[p_start + 2],
                        code[p_start + 3],
                    ]);
                    let off = i32::from_be_bytes([
                        code[p_start + 4],
                        code[p_start + 5],
                        code[p_start + 6],
                        code[p_start + 7],
                    ]);
                    pairs.push((key, pc as isize + off as isize));
                }
                (
                    op,
                    DecodedInsnKind::LookupSwitch {
                        default_bci: pc as isize + default_off as isize,
                        pairs,
                    },
                    end,
                )
            }
            // wide
            0xc4 => {
                let sub = *code
                    .get(pc + 1)
                    .ok_or_else(|| anyhow::anyhow!("truncated wide opcode at pc {pc}"))?;
                let len = match sub {
                    0x84 => 6,
                    0x15..=0x19 | 0x36..=0x3a | 0xa9 => 4,
                    other => bail!("invalid wide sub-opcode 0x{other:02x} at pc {pc}"),
                };
                let end = pc + len;
                if end > code.len() {
                    bail!("truncated wide instruction at pc {pc}");
                }
                (
                    op,
                    DecodedInsnKind::Wide {
                        sub,
                        operands: code[pc + 2..end].to_vec(),
                    },
                    end,
                )
            }
            other => bail!("unassigned JVMS opcode 0x{other:02x} at pc {pc}"),
        };
        insns.push(DecodedInsn { canonical_op, kind });
        pc = next_pc;
    }

    bci_to_idx[code.len()] = Some(insns.len());
    Ok((insns, bci_to_idx))
}

fn canonicalize_code(
    raw: &RawCodeAttr,
    cp: &ConstantPool,
    cp_resolver: &mut CanonicalCpResolver<'_>,
) -> Result<String> {
    let (insns, bci_to_idx) = parse_code_instructions(&raw.code)?;

    let mut hasher = Sha256::new();
    hasher.update(b"rewind-canonical-code-v1\0");
    hasher.update(raw.max_stack.to_be_bytes());
    hasher.update(raw.max_locals.to_be_bytes());

    for insn in &insns {
        hasher.update([insn.canonical_op]);
        match &insn.kind {
            DecodedInsnKind::NoOperand => {}
            DecodedInsnKind::OneByte(b) => hasher.update([*b]),
            DecodedInsnKind::TwoBytes(bs) => hasher.update(bs),
            DecodedInsnKind::CpIndex(idx) => {
                let (digest, _) = cp_resolver.resolve_cp(*idx, 0)?;
                feed_bytes(&mut hasher, &digest);
            }
            DecodedInsnKind::CpInvokeTail(idx, tail) => {
                let (digest, _) = cp_resolver.resolve_cp(*idx, 0)?;
                feed_bytes(&mut hasher, &digest);
                hasher.update(tail);
            }
            DecodedInsnKind::MultiANewArray(idx, dims) => {
                let (digest, _) = cp_resolver.resolve_cp(*idx, 0)?;
                feed_bytes(&mut hasher, &digest);
                hasher.update([*dims]);
            }
            DecodedInsnKind::Branch(target_bci) => {
                feed_canonical_bci(&mut hasher, &bci_to_idx, *target_bci, false);
            }
            DecodedInsnKind::TableSwitch {
                default_bci,
                low,
                high,
                targets,
            } => {
                feed_canonical_bci(&mut hasher, &bci_to_idx, *default_bci, false);
                hasher.update(low.to_be_bytes());
                hasher.update(high.to_be_bytes());
                for target in targets {
                    feed_canonical_bci(&mut hasher, &bci_to_idx, *target, false);
                }
            }
            DecodedInsnKind::LookupSwitch { default_bci, pairs } => {
                feed_canonical_bci(&mut hasher, &bci_to_idx, *default_bci, false);
                hasher.update((pairs.len() as i32).to_be_bytes());
                for (key, target) in pairs {
                    hasher.update(key.to_be_bytes());
                    feed_canonical_bci(&mut hasher, &bci_to_idx, *target, false);
                }
            }
            DecodedInsnKind::Wide { sub, operands } => {
                hasher.update([*sub]);
                hasher.update(operands);
            }
        }
    }

    hasher.update((raw.exception_table.len() as u32).to_be_bytes());
    for handler in &raw.exception_table {
        feed_canonical_bci(&mut hasher, &bci_to_idx, handler.start_pc as isize, false);
        feed_canonical_bci(&mut hasher, &bci_to_idx, handler.end_pc as isize, true);
        feed_canonical_bci(&mut hasher, &bci_to_idx, handler.handler_pc as isize, false);
        let catch_name = if handler.catch_type_idx == 0 {
            "<any>".to_string()
        } else {
            cp.resolve_class_hash_token(handler.catch_type_idx)?
        };
        feed_str(&mut hasher, &catch_name);
    }

    match &raw.stack_map_table {
        None => hasher.update([0]),
        Some(smt_bytes) => {
            hasher.update([1]);
            feed_canonical_stack_map_table(&mut hasher, smt_bytes, cp, &bci_to_idx)?;
        }
    }

    let mut code_rvta = Vec::new();
    if let Some(payload) = &raw.visible_type_annotations {
        parse_type_annotations_attr_with_bci(payload, cp, Some(&bci_to_idx), &mut code_rvta)?;
        code_rvta.sort();
    }
    feed_str_slice(&mut hasher, &code_rvta);

    let mut code_rita = Vec::new();
    if let Some(payload) = &raw.invisible_type_annotations {
        parse_type_annotations_attr_with_bci(payload, cp, Some(&bci_to_idx), &mut code_rita)?;
        code_rita.sort();
    }
    feed_str_slice(&mut hasher, &code_rita);

    Ok(format_sha256(hasher))
}

fn parse_record_attribute(payload: &[u8], cp: &ConstantPool) -> Result<Vec<String>> {
    let mut cursor = ClassCursor::new(payload);
    let count = cursor.read_u16()? as usize;
    let mut components = Vec::with_capacity(count);
    for _ in 0..count {
        let name_idx = cursor.read_u16()?;
        let desc_idx = cursor.read_u16()?;
        let name = cp.resolve_utf8(name_idx)?;
        let desc = cp.resolve_utf8(desc_idx)?;
        let attr_count = cursor.read_u16()? as usize;
        let mut sig: Option<String> = None;
        let mut visible_annotations = Vec::new();
        let mut invisible_annotations = Vec::new();
        let mut visible_type_annotations = Vec::new();
        let mut invisible_type_annotations = Vec::new();
        for _ in 0..attr_count {
            let attr_name_idx = cursor.read_u16()?;
            let attr_len = cursor.read_u32()? as usize;
            let attr_payload = cursor.read_bytes(attr_len)?;
            match cp.resolve_utf8(attr_name_idx)? {
                "Signature" => {
                    if attr_payload.len() != 2 {
                        bail!(
                            "invalid record component Signature attribute length {}",
                            attr_payload.len()
                        );
                    }
                    let sig_idx = u16::from_be_bytes([attr_payload[0], attr_payload[1]]);
                    sig = Some(cp.resolve_utf8(sig_idx)?.to_string());
                }
                "RuntimeVisibleAnnotations" => {
                    parse_annotations_attr(attr_payload, cp, &mut visible_annotations, None)?;
                    visible_annotations.sort();
                }
                "RuntimeInvisibleAnnotations" => {
                    parse_annotations_attr(attr_payload, cp, &mut invisible_annotations, None)?;
                    invisible_annotations.sort();
                }
                "RuntimeVisibleTypeAnnotations" => {
                    parse_type_annotations_attr(attr_payload, cp, &mut visible_type_annotations)?;
                    visible_type_annotations.sort();
                }
                "RuntimeInvisibleTypeAnnotations" => {
                    parse_type_annotations_attr(
                        attr_payload,
                        cp,
                        &mut invisible_type_annotations,
                    )?;
                    invisible_type_annotations.sort();
                }
                _ => {}
            }
        }
        let mut formatted = match sig {
            Some(s) => format!("{name}:{desc}<{s}>"),
            None => format!("{name}:{desc}"),
        };
        let mut ann_sections = Vec::new();
        if !visible_annotations.is_empty() {
            ann_sections.push(format!("rva=[{}]", visible_annotations.join(",")));
        }
        if !invisible_annotations.is_empty() {
            ann_sections.push(format!("ria=[{}]", invisible_annotations.join(",")));
        }
        if !visible_type_annotations.is_empty() {
            ann_sections.push(format!("rvta=[{}]", visible_type_annotations.join(",")));
        }
        if !invisible_type_annotations.is_empty() {
            ann_sections.push(format!("rita=[{}]", invisible_type_annotations.join(",")));
        }
        if !ann_sections.is_empty() {
            formatted.push('{');
            formatted.push_str(&ann_sections.join(";"));
            formatted.push('}');
        }
        components.push(formatted);
    }
    Ok(components)
}

fn parse_class_attributes(
    cursor: &mut ClassCursor<'_>,
    cp: &ConstantPool,
) -> Result<ClassAttributes> {
    let count = cursor.read_u16()? as usize;
    let mut attrs = ClassAttributes::default();
    for _ in 0..count {
        let name_idx = cursor.read_u16()?;
        let len = cursor.read_u32()? as usize;
        let payload = cursor.read_bytes(len)?;
        let attr_name = cp.resolve_utf8(name_idx)?;
        match attr_name {
            "Signature" => {
                if payload.len() != 2 {
                    bail!("invalid Signature attribute length {}", payload.len());
                }
                let sig_idx = u16::from_be_bytes([payload[0], payload[1]]);
                attrs.signature = Some(cp.resolve_utf8(sig_idx)?.to_string());
            }
            "PermittedSubclasses" => {
                let mut ac = ClassCursor::new(payload);
                let n = ac.read_u16()? as usize;
                for _ in 0..n {
                    let cls_idx = ac.read_u16()?;
                    attrs.permitted_subclasses.push(cp.resolve_class_name(cls_idx)?);
                }
                attrs.permitted_subclasses.sort();
            }
            "Record" => {
                if attrs.record_components.is_some() {
                    bail!("duplicate Record attribute");
                }
                attrs.record_components = Some(parse_record_attribute(payload, cp)?);
            }
            "EnclosingMethod" => {
                if payload.len() != 4 {
                    bail!("invalid EnclosingMethod attribute length {}", payload.len());
                }
                if attrs.enclosing_method.is_some() {
                    bail!("duplicate EnclosingMethod attribute");
                }
                let class_idx = u16::from_be_bytes([payload[0], payload[1]]);
                let method_idx = u16::from_be_bytes([payload[2], payload[3]]);
                let enclosing_class = cp.resolve_class_name(class_idx)?;
                let hash_enclosing_class = cp.resolve_class_hash_token(class_idx)?;
                let (method, hash_method) = if method_idx == 0 {
                    (None, None)
                } else {
                    (
                        Some(cp.resolve_name_and_type(method_idx)?),
                        Some(cp.resolve_name_and_type_hash_tokens(method_idx)?),
                    )
                };
                attrs.enclosing_method = Some((enclosing_class, method));
                attrs.hash_enclosing_method = Some((hash_enclosing_class, hash_method));
            }
            "NestHost" => {
                if payload.len() != 2 {
                    bail!("invalid NestHost attribute length {}", payload.len());
                }
                let host_idx = u16::from_be_bytes([payload[0], payload[1]]);
                attrs.nest_host = Some(cp.resolve_class_name(host_idx)?);
            }
            "NestMembers" => {
                let mut ac = ClassCursor::new(payload);
                let n = ac.read_u16()? as usize;
                for _ in 0..n {
                    let cls_idx = ac.read_u16()?;
                    attrs.nest_members.push(cp.resolve_class_name(cls_idx)?);
                }
                attrs.nest_members.sort();
            }
            "InnerClasses" => {
                let mut ac = ClassCursor::new(payload);
                let n = ac.read_u16()? as usize;
                for _ in 0..n {
                    let inner_idx = ac.read_u16()?;
                    let outer_idx = ac.read_u16()?;
                    let inner_name_idx = ac.read_u16()?;
                    let flags = ac.read_u16()?;
                    let inner = if inner_idx == 0 {
                        String::new()
                    } else {
                        cp.resolve_class_name(inner_idx)?
                    };
                    let outer = if outer_idx == 0 {
                        String::new()
                    } else {
                        cp.resolve_class_name(outer_idx)?
                    };
                    let inner_name = if inner_name_idx == 0 {
                        String::new()
                    } else {
                        cp.resolve_utf8(inner_name_idx)?.to_string()
                    };
                    attrs.inner_classes.push((inner, outer, inner_name, flags));
                }
                attrs.inner_classes.sort();
            }
            "RuntimeVisibleAnnotations" => {
                parse_annotations_attr(
                    payload,
                    cp,
                    &mut attrs.visible_annotations,
                    Some(&mut attrs.kotlin_metadata_pairs),
                )?;
                attrs.visible_annotations.sort();
            }
            "RuntimeInvisibleAnnotations" => {
                parse_annotations_attr(
                    payload,
                    cp,
                    &mut attrs.invisible_annotations,
                    Some(&mut attrs.kotlin_metadata_pairs),
                )?;
                attrs.invisible_annotations.sort();
            }
            "RuntimeVisibleTypeAnnotations" => {
                parse_type_annotations_attr(payload, cp, &mut attrs.visible_type_annotations)?;
                attrs.visible_type_annotations.sort();
            }
            "RuntimeInvisibleTypeAnnotations" => {
                parse_type_annotations_attr(payload, cp, &mut attrs.invisible_type_annotations)?;
                attrs.invisible_type_annotations.sort();
            }
            "Module" => {
                attrs.module_attr = Some(parse_module_attr(payload, cp)?);
            }
            "ModulePackages" => {
                let mut ac = ClassCursor::new(payload);
                let n = ac.read_u16()? as usize;
                for _ in 0..n {
                    let pkg_idx = ac.read_u16()?;
                    attrs.module_packages.push(cp.resolve_package_name(pkg_idx)?);
                }
                attrs.module_packages.sort();
            }
            "ModuleMainClass" => {
                if payload.len() != 2 {
                    bail!("invalid ModuleMainClass attribute length {}", payload.len());
                }
                let cls_idx = u16::from_be_bytes([payload[0], payload[1]]);
                attrs.module_main_class = Some(cp.resolve_class_name(cls_idx)?);
            }
            "BootstrapMethods" => {
                let mut ac = ClassCursor::new(payload);
                let n = ac.read_u16()? as usize;
                for _ in 0..n {
                    let method_handle_idx = ac.read_u16()?;
                    let num_args = ac.read_u16()? as usize;
                    let mut arg_indices = Vec::with_capacity(num_args);
                    for _ in 0..num_args {
                        arg_indices.push(ac.read_u16()?);
                    }
                    attrs.raw_bootstrap_methods.push(RawBootstrapMethod {
                        method_handle_idx,
                        arg_indices,
                    });
                }
            }
            "ScalaSig" | "Scala" | "ScalaInlineInfo" => {
                attrs.has_scala_sig = true;
                let digest = format!("sha256:{}", hex::encode(Sha256::digest(payload)));
                attrs
                    .scala_attr_digests
                    .push((attr_name.to_string(), digest));
                attrs.scala_attr_digests.sort();
            }
            "Synthetic" => {
                if !payload.is_empty() {
                    bail!(
                        "invalid class Synthetic attribute length {} (expected 0)",
                        payload.len()
                    );
                }
                attrs.has_synthetic_attr = true;
            }
            // Deliberately ignore SourceFile, SourceDebugExtension, etc.
            _ => {}
        }
    }
    Ok(attrs)
}

struct CanonicalCpResolver<'a> {
    cp: &'a ConstantPool,
    raw_bsms: &'a [RawBootstrapMethod],
    bsm_memo: Vec<Option<([u8; 32], usize)>>,
    cp_memo: Vec<Option<([u8; 32], usize)>>,
    dynamic_ids: Vec<Option<usize>>,
    next_dynamic_id: usize,
    visiting_bsm: Vec<bool>,
    visiting_cp: Vec<bool>,
    resolved_nodes: usize,
    resolved_bytes: usize,
    max_nodes: usize,
    max_bytes: usize,
}

impl<'a> CanonicalCpResolver<'a> {
    fn new(cp: &'a ConstantPool, raw_bsms: &'a [RawBootstrapMethod]) -> Self {
        Self::with_budget(cp, raw_bsms, MAX_CP_RESOLVE_NODES, MAX_CP_RESOLVE_BYTES)
    }

    fn with_budget(
        cp: &'a ConstantPool,
        raw_bsms: &'a [RawBootstrapMethod],
        max_nodes: usize,
        max_bytes: usize,
    ) -> Self {
        Self {
            cp,
            raw_bsms,
            bsm_memo: vec![None; raw_bsms.len()],
            cp_memo: vec![None; cp.entries.len()],
            dynamic_ids: vec![None; cp.entries.len()],
            next_dynamic_id: 0,
            visiting_bsm: vec![false; raw_bsms.len()],
            visiting_cp: vec![false; cp.entries.len()],
            resolved_nodes: 0,
            resolved_bytes: 0,
            max_nodes,
            max_bytes,
        }
    }

    fn charge_budget(&mut self, nodes: usize, bytes: usize) -> Result<()> {
        let next_nodes = self.resolved_nodes.saturating_add(nodes);
        if next_nodes > self.max_nodes {
            bail!(
                "constant pool / bootstrap resolution exceeded node budget ({next_nodes} > {})",
                self.max_nodes
            );
        }
        let next_bytes = self.resolved_bytes.saturating_add(bytes);
        if next_bytes > self.max_bytes {
            bail!(
                "constant pool / bootstrap resolution exceeded byte budget ({next_bytes} > {})",
                self.max_bytes
            );
        }
        self.resolved_nodes = next_nodes;
        self.resolved_bytes = next_bytes;
        Ok(())
    }

    fn resolve_bsm(&mut self, bsm_idx: usize, depth: usize) -> Result<([u8; 32], usize)> {
        let Some(bsm) = self.raw_bsms.get(bsm_idx) else {
            bail!(
                "bootstrap method index #{bsm_idx} out of bounds (count={})",
                self.raw_bsms.len()
            );
        };
        if let Some((cached, sub_depth)) = self.bsm_memo[bsm_idx] {
            if depth + sub_depth > MAX_CP_RESOLVE_DEPTH {
                bail!("bootstrap method resolution exceeded max depth at #{bsm_idx}");
            }
            if depth > 0 {
                self.charge_budget(1, 32)?;
            }
            return Ok((cached, sub_depth));
        }
        if self.visiting_bsm[bsm_idx] {
            bail!("cyclic BootstrapMethods reference at index #{bsm_idx}");
        }
        if depth > MAX_CP_RESOLVE_DEPTH {
            bail!("bootstrap method resolution exceeded max depth at #{bsm_idx}");
        }

        self.visiting_bsm[bsm_idx] = true;
        let result = (|| -> Result<([u8; 32], usize)> {
            let (handle_digest, h_depth) = self.resolve_cp(bsm.method_handle_idx, depth + 1)?;
            let handle_tag = self.cp.get(bsm.method_handle_idx)?.jvms_tag();
            let arg_count = u32::try_from(bsm.arg_indices.len())
                .context("bootstrap method argument count overflow")?;
            self.charge_budget(1, 1 + 4 + 32 + 4)?;

            let mut h = Sha256::new();
            h.update(b"rewind-cp-bsm-v1\0");
            h.update([handle_tag]);
            feed_bytes(&mut h, &handle_digest);
            h.update(arg_count.to_be_bytes());

            let mut max_child_depth = h_depth;
            for &arg_idx in &bsm.arg_indices {
                let (arg_digest, a_depth) = self.resolve_cp(arg_idx, depth + 1)?;
                let arg_tag = self.cp.get(arg_idx)?.jvms_tag();
                self.charge_budget(0, 1 + 4)?;
                max_child_depth = max_child_depth.max(a_depth);
                h.update([arg_tag]);
                feed_bytes(&mut h, &arg_digest);
            }
            let digest: [u8; 32] = h.finalize().into();
            Ok((digest, 1 + max_child_depth))
        })();
        self.visiting_bsm[bsm_idx] = false;

        let (digest, sub_depth) = result?;
        self.bsm_memo[bsm_idx] = Some((digest, sub_depth));
        Ok((digest, sub_depth))
    }

    fn resolve_cp(&mut self, cp_idx: u16, depth: usize) -> Result<([u8; 32], usize)> {
        if depth > MAX_CP_RESOLVE_DEPTH {
            bail!("constant pool resolution exceeded max depth at #{cp_idx}");
        }
        let entry = self.cp.get(cp_idx)?;
        let cp_usize = usize::from(cp_idx);
        if let Some((cached, sub_depth)) = self.cp_memo[cp_usize] {
            if depth + sub_depth > MAX_CP_RESOLVE_DEPTH {
                bail!("constant pool resolution exceeded max depth at #{cp_idx}");
            }
            if depth > 0 {
                self.charge_budget(1, 32)?;
            }
            return Ok((cached, sub_depth));
        }
        if self.visiting_cp[cp_usize] {
            bail!("cyclic constant pool reference at #{cp_idx}");
        }

        self.visiting_cp[cp_usize] = true;
        let result = (|| -> Result<([u8; 32], usize)> {
            let mut h = Sha256::new();
            h.update(b"rewind-cp-node-v1\0");
            h.update([entry.jvms_tag()]);

            let sub_depth = match entry {
                CpEntry::Utf8(s) => {
                    self.charge_budget(1, 4 + s.raw.len())?;
                    feed_bytes(&mut h, &s.raw);
                    0
                }
                CpEntry::Integer(v) => {
                    self.charge_budget(1, 4)?;
                    h.update(v.to_be_bytes());
                    0
                }
                CpEntry::Float(bits) => {
                    self.charge_budget(1, 4)?;
                    h.update(bits.to_be_bytes());
                    0
                }
                CpEntry::Long(v) => {
                    self.charge_budget(1, 8)?;
                    h.update(v.to_be_bytes());
                    0
                }
                CpEntry::Double(bits) => {
                    self.charge_budget(1, 8)?;
                    h.update(bits.to_be_bytes());
                    0
                }
                CpEntry::Class(name_idx) => {
                    let name = self.cp.resolve_utf8_entry(*name_idx)?;
                    self.charge_budget(1, 4 + name.raw.len())?;
                    feed_bytes(&mut h, &name.raw);
                    0
                }
                CpEntry::StringRef(str_idx) => {
                    let s = self.cp.resolve_utf8_entry(*str_idx)?;
                    self.charge_budget(1, 4 + s.raw.len())?;
                    feed_bytes(&mut h, &s.raw);
                    0
                }
                CpEntry::Fieldref(class_idx, nat_idx)
                | CpEntry::Methodref(class_idx, nat_idx)
                | CpEntry::InterfaceMethodref(class_idx, nat_idx) => {
                    let cls = self.cp.resolve_class_utf8_entry(*class_idx)?;
                    let (name, desc) = self.cp.resolve_name_and_type_entries(*nat_idx)?;
                    self.charge_budget(
                        1,
                        12 + cls.raw.len() + name.raw.len() + desc.raw.len(),
                    )?;
                    feed_bytes(&mut h, &cls.raw);
                    feed_bytes(&mut h, &name.raw);
                    feed_bytes(&mut h, &desc.raw);
                    0
                }
                CpEntry::NameAndType(name_idx, desc_idx) => {
                    let name = self.cp.resolve_utf8_entry(*name_idx)?;
                    let desc = self.cp.resolve_utf8_entry(*desc_idx)?;
                    self.charge_budget(1, 8 + name.raw.len() + desc.raw.len())?;
                    feed_bytes(&mut h, &name.raw);
                    feed_bytes(&mut h, &desc.raw);
                    0
                }
                CpEntry::MethodHandle(kind, ref_idx) => {
                    let (target_digest, t_depth) = self.resolve_cp(*ref_idx, depth + 1)?;
                    let target_tag = self.cp.get(*ref_idx)?.jvms_tag();
                    self.charge_budget(1, 1 + 1 + 4 + 32)?;
                    h.update([*kind]);
                    h.update([target_tag]);
                    feed_bytes(&mut h, &target_digest);
                    1 + t_depth
                }
                CpEntry::MethodType(desc_idx) => {
                    let desc = self.cp.resolve_utf8_entry(*desc_idx)?;
                    self.charge_budget(1, 4 + desc.raw.len())?;
                    feed_bytes(&mut h, &desc.raw);
                    0
                }
                CpEntry::Dynamic(bsm_idx, nat_idx) => {
                    let (name, desc) = self.cp.resolve_name_and_type_entries(*nat_idx)?;
                    // Assign a class-wide canonical first-use identity per CONSTANT_Dynamic CP slot
                    // so distinct entries with identical bootstrap specs are never conflated (JVMS 5.4.3.6).
                    let dyn_id = if let Some(id) = self.dynamic_ids[cp_usize] {
                        id
                    } else {
                        let id = self.next_dynamic_id;
                        self.next_dynamic_id += 1;
                        self.dynamic_ids[cp_usize] = Some(id);
                        id
                    };
                    let (bsm_digest, bsm_depth) =
                        self.resolve_bsm(usize::from(*bsm_idx), depth + 1)?;
                    self.charge_budget(
                        1,
                        8 + 4 + 32 + 8 + name.raw.len() + desc.raw.len(),
                    )?;
                    h.update((dyn_id as u64).to_be_bytes());
                    feed_bytes(&mut h, &bsm_digest);
                    feed_bytes(&mut h, &name.raw);
                    feed_bytes(&mut h, &desc.raw);
                    1 + bsm_depth
                }
                CpEntry::InvokeDynamic(bsm_idx, nat_idx) => {
                    let (name, desc) = self.cp.resolve_name_and_type_entries(*nat_idx)?;
                    let (bsm_digest, bsm_depth) =
                        self.resolve_bsm(usize::from(*bsm_idx), depth + 1)?;
                    self.charge_budget(1, 4 + 32 + 8 + name.raw.len() + desc.raw.len())?;
                    feed_bytes(&mut h, &bsm_digest);
                    feed_bytes(&mut h, &name.raw);
                    feed_bytes(&mut h, &desc.raw);
                    1 + bsm_depth
                }
                CpEntry::Module(name_idx) | CpEntry::Package(name_idx) => {
                    let name = self.cp.resolve_utf8_entry(*name_idx)?;
                    self.charge_budget(1, 4 + name.raw.len())?;
                    feed_bytes(&mut h, &name.raw);
                    0
                }
            };

            let digest: [u8; 32] = h.finalize().into();
            Ok((digest, sub_depth))
        })();
        self.visiting_cp[cp_usize] = false;

        let (digest, sub_depth) = result?;
        self.cp_memo[cp_usize] = Some((digest, sub_depth));
        Ok((digest, sub_depth))
    }
}

fn validate_bootstrap_methods(raw_bsms: &[RawBootstrapMethod], cp: &ConstantPool) -> Result<()> {
    let mut resolver = CanonicalCpResolver::new(cp, raw_bsms);
    for idx in 0..raw_bsms.len() {
        resolver.resolve_bsm(idx, 0)?;
    }
    Ok(())
}

fn parse_method_parameters_attr(
    payload: &[u8],
    cp: &ConstantPool,
) -> Result<(Vec<CanonicalMethodParameter>, Vec<Option<String>>)> {
    let mut cursor = ClassCursor::new(payload);
    let count = cursor.read_u8()? as usize;
    let mut params = Vec::with_capacity(count);
    let mut hash_names = Vec::with_capacity(count);
    for _ in 0..count {
        let name_idx = cursor.read_u16()?;
        let access_flags = cursor.read_u16()?;
        let (name, hash_name) = if name_idx == 0 {
            (None, None)
        } else {
            (
                Some(cp.resolve_utf8(name_idx)?.to_string()),
                Some(cp.resolve_utf8_hash_token(name_idx)?),
            )
        };
        params.push(CanonicalMethodParameter { name, access_flags });
        hash_names.push(hash_name);
    }
    if cursor.remaining() != 0 {
        bail!(
            "trailing {} byte(s) in MethodParameters attribute",
            cursor.remaining()
        );
    }
    Ok((params, hash_names))
}

/// Parse a JVM `.class` byte buffer into a canonical, index-independent ABI & bytecode fingerprint.
pub fn fingerprint_class_bytes(bytes: &[u8]) -> Result<ClassAbiFingerprint> {
    let raw_sha256 = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));

    let mut cursor = ClassCursor::new(bytes);
    let magic = cursor.read_u32()?;
    if magic != CLASS_FILE_MAGIC {
        bail!("invalid .class magic 0x{magic:08x} (expected 0x{CLASS_FILE_MAGIC:08x})");
    }
    let minor_version = cursor.read_u16()?;
    let major_version = cursor.read_u16()?;
    let cp = ConstantPool::parse(&mut cursor)?;

    let access_flags = cursor.read_u16()?;
    let this_class_idx = cursor.read_u16()?;
    let class_name = cp.resolve_class_name(this_class_idx)?;
    let hash_class_name = cp.resolve_class_hash_token(this_class_idx)?;

    let super_class_idx = cursor.read_u16()?;
    let (super_class, hash_super_class) = if super_class_idx == 0 {
        (None, None)
    } else {
        (
            Some(cp.resolve_class_name(super_class_idx)?),
            Some(cp.resolve_class_hash_token(super_class_idx)?),
        )
    };

    let interfaces_count = cursor.read_u16()? as usize;
    let mut interfaces = Vec::with_capacity(interfaces_count);
    let mut hash_interfaces = Vec::with_capacity(interfaces_count);
    for _ in 0..interfaces_count {
        let iface_idx = cursor.read_u16()?;
        interfaces.push(cp.resolve_class_name(iface_idx)?);
        hash_interfaces.push(cp.resolve_class_hash_token(iface_idx)?);
    }

    // Parse fields.
    let fields_count = cursor.read_u16()? as usize;
    let mut raw_fields = Vec::with_capacity(fields_count);
    for _ in 0..fields_count {
        let field_flags = cursor.read_u16()?;
        let name_idx = cursor.read_u16()?;
        let desc_idx = cursor.read_u16()?;
        let name = cp.resolve_utf8(name_idx)?.to_string();
        let descriptor = cp.resolve_utf8(desc_idx)?.to_string();
        let hash_name = cp.resolve_utf8_hash_token(name_idx)?;
        let hash_descriptor = cp.resolve_utf8_hash_token(desc_idx)?;
        let attr_count = cursor.read_u16()? as usize;
        let mut signature: Option<String> = None;
        let mut hash_signature: Option<String> = None;
        let mut constant_value: Option<String> = None;
        let mut visible_annotations = Vec::new();
        let mut invisible_annotations = Vec::new();
        let mut visible_type_annotations = Vec::new();
        let mut invisible_type_annotations = Vec::new();
        let mut has_synthetic_attr = false;
        for _ in 0..attr_count {
            let attr_name_idx = cursor.read_u16()?;
            let attr_len = cursor.read_u32()? as usize;
            let payload = cursor.read_bytes(attr_len)?;
            match cp.resolve_utf8(attr_name_idx)? {
                "Signature" => {
                    if payload.len() != 2 {
                        bail!("invalid field Signature attribute length {}", payload.len());
                    }
                    let idx = u16::from_be_bytes([payload[0], payload[1]]);
                    signature = Some(cp.resolve_utf8(idx)?.to_string());
                    hash_signature = Some(cp.resolve_utf8_hash_token(idx)?);
                }
                "ConstantValue" => {
                    if payload.len() != 2 {
                        bail!("invalid ConstantValue attribute length {}", payload.len());
                    }
                    let idx = u16::from_be_bytes([payload[0], payload[1]]);
                    constant_value = Some(cp.resolve_canonical(idx)?);
                }
                "RuntimeVisibleAnnotations" => {
                    parse_annotations_attr(payload, &cp, &mut visible_annotations, None)?;
                    visible_annotations.sort();
                }
                "RuntimeInvisibleAnnotations" => {
                    parse_annotations_attr(payload, &cp, &mut invisible_annotations, None)?;
                    invisible_annotations.sort();
                }
                "RuntimeVisibleTypeAnnotations" => {
                    parse_type_annotations_attr(payload, &cp, &mut visible_type_annotations)?;
                    visible_type_annotations.sort();
                }
                "RuntimeInvisibleTypeAnnotations" => {
                    parse_type_annotations_attr(payload, &cp, &mut invisible_type_annotations)?;
                    invisible_type_annotations.sort();
                }
                "Synthetic" => {
                    if !payload.is_empty() {
                        bail!(
                            "invalid field Synthetic attribute length {} (expected 0)",
                            payload.len()
                        );
                    }
                    has_synthetic_attr = true;
                }
                _ => {}
            }
        }
        let effective_field_flags = field_flags | if has_synthetic_attr { ACC_SYNTHETIC } else { 0 };
        raw_fields.push(RawField {
            canonical: CanonicalField {
                name,
                descriptor,
                access_flags: effective_field_flags,
                signature,
                constant_value,
                visible_annotations,
                invisible_annotations,
                visible_type_annotations,
                invisible_type_annotations,
            },
            hash_name,
            hash_descriptor,
            hash_signature,
        });
    }
    raw_fields.sort_by(|a, b| {
        a.canonical
            .name
            .cmp(&b.canonical.name)
            .then_with(|| a.canonical.descriptor.cmp(&b.canonical.descriptor))
            .then_with(|| a.hash_name.cmp(&b.hash_name))
            .then_with(|| a.hash_descriptor.cmp(&b.hash_descriptor))
    });

    // Parse methods (deferring Code canonicalization until BootstrapMethods is read).
    let methods_count = cursor.read_u16()? as usize;
    let mut raw_methods = Vec::with_capacity(methods_count);
    for _ in 0..methods_count {
        let method_flags = cursor.read_u16()?;
        let name_idx = cursor.read_u16()?;
        let desc_idx = cursor.read_u16()?;
        let name = cp.resolve_utf8(name_idx)?.to_string();
        let descriptor = cp.resolve_utf8(desc_idx)?.to_string();
        let hash_name = cp.resolve_utf8_hash_token(name_idx)?;
        let hash_descriptor = cp.resolve_utf8_hash_token(desc_idx)?;
        let attr_count = cursor.read_u16()? as usize;
        let mut signature: Option<String> = None;
        let mut hash_signature: Option<String> = None;
        let mut exceptions = Vec::new();
        let mut hash_exceptions = Vec::new();
        let mut raw_code: Option<RawCodeAttr> = None;
        let mut parameters: Option<(Vec<CanonicalMethodParameter>, Vec<Option<String>>)> = None;
        let mut visible_annotations = Vec::new();
        let mut invisible_annotations = Vec::new();
        let mut visible_parameter_annotations = Vec::new();
        let mut invisible_parameter_annotations = Vec::new();
        let mut visible_type_annotations = Vec::new();
        let mut invisible_type_annotations = Vec::new();
        let mut annotation_default: Option<String> = None;
        let mut has_synthetic_attr = false;
        for _ in 0..attr_count {
            let attr_name_idx = cursor.read_u16()?;
            let attr_len = cursor.read_u32()? as usize;
            let payload = cursor.read_bytes(attr_len)?;
            match cp.resolve_utf8(attr_name_idx)? {
                "Signature" => {
                    if payload.len() != 2 {
                        bail!("invalid method Signature attribute length {}", payload.len());
                    }
                    let idx = u16::from_be_bytes([payload[0], payload[1]]);
                    signature = Some(cp.resolve_utf8(idx)?.to_string());
                    hash_signature = Some(cp.resolve_utf8_hash_token(idx)?);
                }
                "Exceptions" => {
                    let mut ac = ClassCursor::new(payload);
                    let n = ac.read_u16()? as usize;
                    for _ in 0..n {
                        let ex_idx = ac.read_u16()?;
                        exceptions.push(cp.resolve_class_name(ex_idx)?);
                        hash_exceptions.push(cp.resolve_class_hash_token(ex_idx)?);
                    }
                    // Preserve declaration order: Exceptions order is reflection-observable and
                    // bound by type_annotation throws_target (0x17) indices.
                }
                "Code" => {
                    raw_code = Some(parse_raw_code_attr(payload, &cp)?);
                }
                "MethodParameters" => {
                    if parameters.is_some() {
                        bail!("duplicate MethodParameters attribute on method '{name}{descriptor}'");
                    }
                    parameters = Some(parse_method_parameters_attr(payload, &cp)?);
                }
                "RuntimeVisibleAnnotations" => {
                    parse_annotations_attr(payload, &cp, &mut visible_annotations, None)?;
                    visible_annotations.sort();
                }
                "RuntimeInvisibleAnnotations" => {
                    parse_annotations_attr(payload, &cp, &mut invisible_annotations, None)?;
                    invisible_annotations.sort();
                }
                "RuntimeVisibleParameterAnnotations" => {
                    visible_parameter_annotations = parse_parameter_annotations_attr(payload, &cp)?;
                }
                "RuntimeInvisibleParameterAnnotations" => {
                    invisible_parameter_annotations =
                        parse_parameter_annotations_attr(payload, &cp)?;
                }
                "RuntimeVisibleTypeAnnotations" => {
                    parse_type_annotations_attr(payload, &cp, &mut visible_type_annotations)?;
                    visible_type_annotations.sort();
                }
                "RuntimeInvisibleTypeAnnotations" => {
                    parse_type_annotations_attr(payload, &cp, &mut invisible_type_annotations)?;
                    invisible_type_annotations.sort();
                }
                "AnnotationDefault" => {
                    let mut ac = ClassCursor::new(payload);
                    annotation_default = Some(parse_element_value(&mut ac, &cp, 0)?);
                }
                "Synthetic" => {
                    if !payload.is_empty() {
                        bail!(
                            "invalid method Synthetic attribute length {} (expected 0)",
                            payload.len()
                        );
                    }
                    has_synthetic_attr = true;
                }
                _ => {}
            }
        }
        let (parameters, parameter_hash_names) = parameters.unwrap_or_default();
        let effective_method_flags = method_flags | if has_synthetic_attr { ACC_SYNTHETIC } else { 0 };
        raw_methods.push(RawMethod {
            access_flags: effective_method_flags,
            name,
            descriptor,
            hash_name,
            hash_descriptor,
            signature,
            hash_signature,
            exceptions,
            hash_exceptions,
            raw_code,
            parameters,
            parameter_hash_names,
            visible_annotations,
            invisible_annotations,
            visible_parameter_annotations,
            invisible_parameter_annotations,
            visible_type_annotations,
            invisible_type_annotations,
            annotation_default,
        });
    }

    let class_attrs = parse_class_attributes(&mut cursor, &cp)?;
    validate_bootstrap_methods(&class_attrs.raw_bootstrap_methods, &cp)?;
    let access_flags = access_flags
        | if class_attrs.has_synthetic_attr {
            ACC_SYNTHETIC
        } else {
            0
        };

    raw_methods.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.descriptor.cmp(&b.descriptor))
            .then_with(|| a.hash_name.cmp(&b.hash_name))
            .then_with(|| a.hash_descriptor.cmp(&b.hash_descriptor))
    });

    let mut cp_resolver = CanonicalCpResolver::new(&cp, &class_attrs.raw_bootstrap_methods);
    let mut method_code_hashes = Vec::with_capacity(raw_methods.len());
    for rm in &raw_methods {
        let canonical_code_sha256 = match rm.raw_code {
            Some(ref raw) => Some(canonicalize_code(raw, &cp, &mut cp_resolver)?),
            None => None,
        };
        method_code_hashes.push(canonical_code_sha256);
    }

    let has_kotlin_metadata = class_attrs.kotlin_metadata_pairs.is_some();
    let kotlin_metadata_sha256 = class_attrs.kotlin_metadata_pairs.as_ref().map(|pairs| {
        let mut h = Sha256::new();
        h.update(b"rewind-kotlin-metadata-v1\0");
        h.update((pairs.len() as u32).to_be_bytes());
        for (k, v) in pairs {
            feed_str(&mut h, k);
            feed_str(&mut h, v);
        }
        format_sha256(h)
    });

    // Compute canonical ABI SHA-256 (excludes method Code bodies and debug attributes).
    let mut abi_hasher = Sha256::new();
    abi_hasher.update(b"rewind-abi-v1\0");
    feed_str(&mut abi_hasher, &hash_class_name);
    abi_hasher.update(major_version.to_be_bytes());
    abi_hasher.update(minor_version.to_be_bytes());
    abi_hasher.update(access_flags.to_be_bytes());
    feed_opt_str(&mut abi_hasher, hash_super_class.as_deref());
    feed_str_slice(&mut abi_hasher, &hash_interfaces);
    feed_opt_str(&mut abi_hasher, class_attrs.signature.as_deref());
    feed_str_slice(&mut abi_hasher, &class_attrs.permitted_subclasses);
    match &class_attrs.record_components {
        None => abi_hasher.update([0]),
        Some(components) => {
            abi_hasher.update([1]);
            feed_str_slice(&mut abi_hasher, components);
        }
    }
    match &class_attrs.hash_enclosing_method {
        None => abi_hasher.update([0]),
        Some((cls, method)) => {
            abi_hasher.update([1]);
            feed_str(&mut abi_hasher, cls);
            match method {
                None => abi_hasher.update([0]),
                Some((name, desc)) => {
                    abi_hasher.update([1]);
                    feed_str(&mut abi_hasher, name);
                    feed_str(&mut abi_hasher, desc);
                }
            }
        }
    }
    feed_opt_str(&mut abi_hasher, class_attrs.nest_host.as_deref());
    feed_str_slice(&mut abi_hasher, &class_attrs.nest_members);

    abi_hasher.update((class_attrs.inner_classes.len() as u32).to_be_bytes());
    for (inner, outer, inner_name, flags) in &class_attrs.inner_classes {
        feed_str(&mut abi_hasher, inner);
        feed_str(&mut abi_hasher, outer);
        feed_str(&mut abi_hasher, inner_name);
        abi_hasher.update(flags.to_be_bytes());
    }
    feed_str_slice(&mut abi_hasher, &class_attrs.visible_annotations);
    feed_str_slice(&mut abi_hasher, &class_attrs.invisible_annotations);
    feed_str_slice(&mut abi_hasher, &class_attrs.visible_type_annotations);
    feed_str_slice(&mut abi_hasher, &class_attrs.invisible_type_annotations);
    match &class_attrs.module_attr {
        None => abi_hasher.update([0]),
        Some(m) => {
            abi_hasher.update([1]);
            feed_str(&mut abi_hasher, &m.module_name);
            abi_hasher.update(m.module_flags.to_be_bytes());
            feed_opt_str(&mut abi_hasher, m.module_version.as_deref());
            abi_hasher.update((m.requires.len() as u32).to_be_bytes());
            for (req_mod, req_flags, req_ver) in &m.requires {
                feed_str(&mut abi_hasher, req_mod);
                abi_hasher.update(req_flags.to_be_bytes());
                feed_opt_str(&mut abi_hasher, req_ver.as_deref());
            }
            abi_hasher.update((m.exports.len() as u32).to_be_bytes());
            for (pkg, flags, to_mods) in &m.exports {
                feed_str(&mut abi_hasher, pkg);
                abi_hasher.update(flags.to_be_bytes());
                feed_str_slice(&mut abi_hasher, to_mods);
            }
            abi_hasher.update((m.opens.len() as u32).to_be_bytes());
            for (pkg, flags, to_mods) in &m.opens {
                feed_str(&mut abi_hasher, pkg);
                abi_hasher.update(flags.to_be_bytes());
                feed_str_slice(&mut abi_hasher, to_mods);
            }
            feed_str_slice(&mut abi_hasher, &m.uses);
            abi_hasher.update((m.provides.len() as u32).to_be_bytes());
            for (svc, with_classes) in &m.provides {
                feed_str(&mut abi_hasher, svc);
                feed_str_slice(&mut abi_hasher, with_classes);
            }
        }
    }
    feed_str_slice(&mut abi_hasher, &class_attrs.module_packages);
    feed_opt_str(&mut abi_hasher, class_attrs.module_main_class.as_deref());
    abi_hasher.update([u8::from(has_kotlin_metadata)]);
    feed_opt_str(&mut abi_hasher, kotlin_metadata_sha256.as_deref());
    abi_hasher.update([u8::from(class_attrs.has_scala_sig)]);
    abi_hasher.update((class_attrs.scala_attr_digests.len() as u32).to_be_bytes());
    for (attr_name, digest) in &class_attrs.scala_attr_digests {
        feed_str(&mut abi_hasher, attr_name);
        feed_str(&mut abi_hasher, digest);
    }

    abi_hasher.update((raw_fields.len() as u32).to_be_bytes());
    for rf in &raw_fields {
        let f = &rf.canonical;
        feed_str(&mut abi_hasher, &rf.hash_name);
        feed_str(&mut abi_hasher, &rf.hash_descriptor);
        abi_hasher.update(f.access_flags.to_be_bytes());
        feed_opt_str(&mut abi_hasher, rf.hash_signature.as_deref());
        feed_opt_str(&mut abi_hasher, f.constant_value.as_deref());
        feed_str_slice(&mut abi_hasher, &f.visible_annotations);
        feed_str_slice(&mut abi_hasher, &f.invisible_annotations);
        feed_str_slice(&mut abi_hasher, &f.visible_type_annotations);
        feed_str_slice(&mut abi_hasher, &f.invisible_type_annotations);
    }

    abi_hasher.update((raw_methods.len() as u32).to_be_bytes());
    for m in &raw_methods {
        feed_str(&mut abi_hasher, &m.hash_name);
        feed_str(&mut abi_hasher, &m.hash_descriptor);
        abi_hasher.update(m.access_flags.to_be_bytes());
        feed_opt_str(&mut abi_hasher, m.hash_signature.as_deref());
        feed_str_slice(&mut abi_hasher, &m.hash_exceptions);
        abi_hasher.update((m.parameters.len() as u32).to_be_bytes());
        for (param, hash_name) in m.parameters.iter().zip(&m.parameter_hash_names) {
            feed_opt_str(&mut abi_hasher, hash_name.as_deref());
            abi_hasher.update(param.access_flags.to_be_bytes());
        }
        feed_str_slice(&mut abi_hasher, &m.visible_annotations);
        feed_str_slice(&mut abi_hasher, &m.invisible_annotations);
        abi_hasher.update((m.visible_parameter_annotations.len() as u32).to_be_bytes());
        for param_anns in &m.visible_parameter_annotations {
            feed_str_slice(&mut abi_hasher, param_anns);
        }
        abi_hasher.update((m.invisible_parameter_annotations.len() as u32).to_be_bytes());
        for param_anns in &m.invisible_parameter_annotations {
            feed_str_slice(&mut abi_hasher, param_anns);
        }
        feed_str_slice(&mut abi_hasher, &m.visible_type_annotations);
        feed_str_slice(&mut abi_hasher, &m.invisible_type_annotations);
        feed_opt_str(&mut abi_hasher, m.annotation_default.as_deref());
    }
    let abi_sha256 = format_sha256(abi_hasher);

    // Compute canonical Bytecode SHA-256 across all sorted methods.
    let mut bc_hasher = Sha256::new();
    bc_hasher.update(b"rewind-bytecode-v1\0");
    bc_hasher.update((raw_methods.len() as u32).to_be_bytes());
    for (m, code_hash) in raw_methods.iter().zip(&method_code_hashes) {
        feed_str(&mut bc_hasher, &m.hash_name);
        feed_str(&mut bc_hasher, &m.hash_descriptor);
        feed_opt_str(&mut bc_hasher, code_hash.as_deref());
    }
    let bytecode_sha256 = format_sha256(bc_hasher);

    let fields = raw_fields.into_iter().map(|rf| rf.canonical).collect();
    let methods = raw_methods
        .into_iter()
        .zip(method_code_hashes)
        .map(|(rm, canonical_code_sha256)| CanonicalMethod {
            name: rm.name,
            descriptor: rm.descriptor,
            access_flags: rm.access_flags,
            signature: rm.signature,
            exceptions: rm.exceptions,
            canonical_code_sha256,
            parameters: rm.parameters,
            visible_annotations: rm.visible_annotations,
            invisible_annotations: rm.invisible_annotations,
            visible_parameter_annotations: rm.visible_parameter_annotations,
            invisible_parameter_annotations: rm.invisible_parameter_annotations,
            visible_type_annotations: rm.visible_type_annotations,
            invisible_type_annotations: rm.invisible_type_annotations,
            annotation_default: rm.annotation_default,
        })
        .collect();

    Ok(ClassAbiFingerprint {
        class_name,
        major_version,
        minor_version,
        access_flags,
        super_class,
        interfaces,
        signature: class_attrs.signature,
        permitted_subclasses: class_attrs.permitted_subclasses,
        record_components: class_attrs.record_components,
        enclosing_method: class_attrs.enclosing_method,
        has_kotlin_metadata,
        kotlin_metadata_sha256,
        fields,
        methods,
        abi_sha256,
        bytecode_sha256,
        raw_sha256,
    })
}

// ---------------------------------------------------------------------------
// Discrepancy Classification & Tree Comparison
// ---------------------------------------------------------------------------

fn remediation_for_kind(kind: IcDiscrepancyKind) -> String {
    match kind {
        IcDiscrepancyKind::MissingInIncremental => {
            "A class produced by a clean build is missing in the incremental output; run `./gradlew --rerun-tasks` and check annotation-processor or custom codegen incremental inputs/outputs."
        }
        IcDiscrepancyKind::StaleExtraInIncremental => {
            "An orphan `.class` remains in incremental output after deletion/rename; run `./gradlew clean` and verify compiler incremental cleanup or stale build-dir outputs."
        }
        IcDiscrepancyKind::AbiMismatch => {
            "Upstream ABI change (superclass, interfaces, sealed PermittedSubclasses, record components, or signatures) was not propagated incrementally; run `./gradlew --rerun-tasks` and inspect incremental compilation tracking (Java/Kotlin/Scala)."
        }
        IcDiscrepancyKind::ConstantValueDrift => {
            "Stale inlined `static final` / `const val` ConstantValue detected; recompile dependents cleanly (`./gradlew --rerun-tasks`) or avoid compile-time constant inlining across module boundaries."
        }
        IcDiscrepancyKind::InlineOrBytecodeDrift => {
            "Method bytecode diverged despite matching ABI (typical of Kotlin `inline fun`, default arguments, or inlined constants); run `./gradlew --rerun-tasks` and check Kotlin IC / compiler plugin caches."
        }
        IcDiscrepancyKind::KotlinMetadataDrift => {
            "`@kotlin.Metadata` diverged while JVM signatures matched (e.g., inline function body, sealed/typealias, or default-param metadata staleness); run `./gradlew --rerun-tasks` and ensure `kotlin.incremental` tracks ABI changes."
        }
        IcDiscrepancyKind::ClassParseError => {
            "Failed to parse `.class` file as valid JVMS bytecode; clean the build directory (`./gradlew clean`) to remove any partially written or corrupted classfiles."
        }
    }
    .to_string()
}

/// Compare two canonical class fingerprints and pinpoint any ABI, constant, metadata, or bytecode drift.
pub fn compare_class_fingerprints(
    rel_path: &str,
    language_hint: &str,
    inc: &ClassAbiFingerprint,
    clean: &ClassAbiFingerprint,
) -> Option<IcDiscrepancy> {
    if inc.abi_sha256 == clean.abi_sha256 && inc.bytecode_sha256 == clean.bytecode_sha256 {
        return None;
    }

    let mut details = Vec::new();
    let mut has_jvm_abi_diff = false;
    let mut has_constant_value_diff = false;
    let mut has_kotlin_metadata_diff = false;
    let mut has_bytecode_diff = false;

    if inc.class_name != clean.class_name {
        has_jvm_abi_diff = true;
        details.push(format!(
            "class_name differs: incremental '{}' vs clean '{}'",
            inc.class_name, clean.class_name
        ));
    }
    if (inc.major_version, inc.minor_version) != (clean.major_version, clean.minor_version) {
        has_jvm_abi_diff = true;
        details.push(format!(
            "classfile version differs: incremental {}.{} vs clean {}.{}",
            inc.major_version, inc.minor_version, clean.major_version, clean.minor_version
        ));
    }
    if inc.access_flags != clean.access_flags {
        has_jvm_abi_diff = true;
        details.push(format!(
            "class access_flags differ: incremental 0x{:04x} vs clean 0x{:04x}",
            inc.access_flags, clean.access_flags
        ));
    }
    if inc.super_class != clean.super_class {
        has_jvm_abi_diff = true;
        details.push(format!(
            "super_class differs: incremental {:?} vs clean {:?}",
            inc.super_class, clean.super_class
        ));
    }
    if inc.interfaces != clean.interfaces {
        has_jvm_abi_diff = true;
        details.push(format!(
            "interfaces differ: incremental {:?} vs clean {:?}",
            inc.interfaces, clean.interfaces
        ));
    }
    if inc.signature != clean.signature {
        has_jvm_abi_diff = true;
        details.push(format!(
            "class generic Signature differs: incremental {:?} vs clean {:?}",
            inc.signature, clean.signature
        ));
    }
    if inc.permitted_subclasses != clean.permitted_subclasses {
        has_jvm_abi_diff = true;
        details.push(format!(
            "PermittedSubclasses differs: incremental {:?} vs clean {:?}",
            inc.permitted_subclasses, clean.permitted_subclasses
        ));
    }
    if inc.record_components != clean.record_components {
        has_jvm_abi_diff = true;
        details.push(format!(
            "Record components differ: incremental {:?} vs clean {:?}",
            inc.record_components, clean.record_components
        ));
    }
    if inc.enclosing_method != clean.enclosing_method {
        has_jvm_abi_diff = true;
        details.push(format!(
            "EnclosingMethod differs: incremental {:?} vs clean {:?}",
            inc.enclosing_method, clean.enclosing_method
        ));
    }

    // Diff fields keyed by (name, descriptor).
    let inc_fields: BTreeMap<(&str, &str), &CanonicalField> = inc
        .fields
        .iter()
        .map(|f| ((f.name.as_str(), f.descriptor.as_str()), f))
        .collect();
    let clean_fields: BTreeMap<(&str, &str), &CanonicalField> = clean
        .fields
        .iter()
        .map(|f| ((f.name.as_str(), f.descriptor.as_str()), f))
        .collect();

    for (&key, cf) in &clean_fields {
        match inc_fields.get(&key) {
            None => {
                has_jvm_abi_diff = true;
                details.push(format!(
                    "field '{}:{}' missing in incremental class",
                    cf.name, cf.descriptor
                ));
            }
            Some(inf) => {
                if inf.access_flags != cf.access_flags || inf.signature != cf.signature {
                    has_jvm_abi_diff = true;
                    details.push(format!(
                        "field '{}:{}' ABI/signature differs (flags 0x{:04x} vs 0x{:04x})",
                        cf.name, cf.descriptor, inf.access_flags, cf.access_flags
                    ));
                }
                if inf.visible_annotations != cf.visible_annotations
                    || inf.invisible_annotations != cf.invisible_annotations
                    || inf.visible_type_annotations != cf.visible_type_annotations
                    || inf.invisible_type_annotations != cf.invisible_type_annotations
                {
                    has_jvm_abi_diff = true;
                    details.push(format!(
                        "field '{}:{}' annotations differ",
                        cf.name, cf.descriptor
                    ));
                }
                if inf.constant_value != cf.constant_value {
                    has_constant_value_diff = true;
                    details.push(format!(
                        "field '{}:{}' ConstantValue differs: incremental {:?} vs clean {:?}",
                        cf.name, cf.descriptor, inf.constant_value, cf.constant_value
                    ));
                }
            }
        }
    }
    for (&key, inf) in &inc_fields {
        if !clean_fields.contains_key(&key) {
            has_jvm_abi_diff = true;
            details.push(format!(
                "stale extra field '{}:{}' in incremental class",
                inf.name, inf.descriptor
            ));
        }
    }

    // Diff methods keyed by (name, descriptor).
    let inc_methods: BTreeMap<(&str, &str), &CanonicalMethod> = inc
        .methods
        .iter()
        .map(|m| ((m.name.as_str(), m.descriptor.as_str()), m))
        .collect();
    let clean_methods: BTreeMap<(&str, &str), &CanonicalMethod> = clean
        .methods
        .iter()
        .map(|m| ((m.name.as_str(), m.descriptor.as_str()), m))
        .collect();

    for (&key, cm) in &clean_methods {
        match inc_methods.get(&key) {
            None => {
                has_jvm_abi_diff = true;
                details.push(format!(
                    "method '{}{}' missing in incremental class",
                    cm.name, cm.descriptor
                ));
            }
            Some(inm) => {
                if inm.access_flags != cm.access_flags
                    || inm.signature != cm.signature
                    || inm.exceptions != cm.exceptions
                {
                    has_jvm_abi_diff = true;
                    details.push(format!(
                        "method '{}{}' ABI/signature/exceptions differ",
                        cm.name, cm.descriptor
                    ));
                }
                if inm.parameters != cm.parameters {
                    has_jvm_abi_diff = true;
                    details.push(format!(
                        "method '{}{}' MethodParameters differ",
                        cm.name, cm.descriptor
                    ));
                }
                if inm.visible_annotations != cm.visible_annotations
                    || inm.invisible_annotations != cm.invisible_annotations
                    || inm.visible_parameter_annotations != cm.visible_parameter_annotations
                    || inm.invisible_parameter_annotations != cm.invisible_parameter_annotations
                    || inm.visible_type_annotations != cm.visible_type_annotations
                    || inm.invisible_type_annotations != cm.invisible_type_annotations
                    || inm.annotation_default != cm.annotation_default
                {
                    has_jvm_abi_diff = true;
                    details.push(format!(
                        "method '{}{}' annotations/AnnotationDefault differ",
                        cm.name, cm.descriptor
                    ));
                }
                if inm.canonical_code_sha256 != cm.canonical_code_sha256 {
                    has_bytecode_diff = true;
                    details.push(format!(
                        "method '{}{}' canonical bytecode differs",
                        cm.name, cm.descriptor
                    ));
                }
            }
        }
    }
    for (&key, inm) in &inc_methods {
        if !clean_methods.contains_key(&key) {
            has_jvm_abi_diff = true;
            details.push(format!(
                "stale extra method '{}{}' in incremental class",
                inm.name, inm.descriptor
            ));
        }
    }

    if inc.has_kotlin_metadata != clean.has_kotlin_metadata
        || inc.kotlin_metadata_sha256 != clean.kotlin_metadata_sha256
    {
        has_kotlin_metadata_diff = true;
        details.push(format!(
            "@kotlin.Metadata differs: incremental {:?} vs clean {:?}",
            inc.kotlin_metadata_sha256, clean.kotlin_metadata_sha256
        ));
    }

    if inc.abi_sha256 != clean.abi_sha256
        && !has_jvm_abi_diff
        && !has_constant_value_diff
        && !has_kotlin_metadata_diff
    {
        has_jvm_abi_diff = true;
        details.push(
            "class attributes (NestHost/NestMembers/InnerClasses/EnclosingMethod/Annotations/Module/ScalaSig) or raw MUTF-8 strings differ"
                .to_string(),
        );
    }

    let kind = if has_jvm_abi_diff {
        IcDiscrepancyKind::AbiMismatch
    } else if has_constant_value_diff {
        IcDiscrepancyKind::ConstantValueDrift
    } else if has_kotlin_metadata_diff {
        IcDiscrepancyKind::KotlinMetadataDrift
    } else if has_bytecode_diff || inc.bytecode_sha256 != clean.bytecode_sha256 {
        IcDiscrepancyKind::InlineOrBytecodeDrift
    } else {
        IcDiscrepancyKind::AbiMismatch
    };

    Some(IcDiscrepancy {
        relative_class_path: rel_path.to_string(),
        class_name: clean.class_name.clone(),
        language_hint: language_hint.to_string(),
        kind,
        details,
        incremental_abi_sha256: Some(inc.abi_sha256.clone()),
        clean_abi_sha256: Some(clean.abi_sha256.clone()),
        incremental_bytecode_sha256: Some(inc.bytecode_sha256.clone()),
        clean_bytecode_sha256: Some(clean.bytecode_sha256.clone()),
        remediation: remediation_for_kind(kind),
    })
}

fn to_posix_path(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            other => Some(other.as_os_str().to_string_lossy().into_owned()),
        })
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn is_rewind_internal_dir_name(name: &str) -> bool {
    matches!(name, ".rewind" | ".rewind-rt" | ".rewind-gradle-home")
}

fn should_visit_for_class_dir_discovery(project_dir: &Path, entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let is_symlink_class_dir = entry.file_type().is_symlink()
        && entry
            .path()
            .strip_prefix(project_dir)
            .is_ok_and(is_compiled_class_dir_rel);
    if !entry.file_type().is_dir() && !is_symlink_class_dir {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    if matches!(name.as_ref(), ".git" | ".gradle" | "src")
        || is_rewind_internal_dir_name(name.as_ref())
    {
        return false;
    }
    // Do not recurse into package subdirectories inside an already-matched output dir.
    if let Some(parent) = entry.path().parent() {
        if let Ok(rel_parent) = parent.strip_prefix(project_dir) {
            if is_compiled_class_dir_rel(rel_parent) {
                return false;
            }
        }
    }
    true
}

fn is_compiled_class_dir_rel(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let len = comps.len();
    let gradle_match = len >= 4
        && comps[len - 4] == "build"
        && comps[len - 3] == "classes"
        && matches!(comps[len - 2].as_str(), "java" | "kotlin" | "scala");
    let maven_match = len >= 2
        && comps[len - 2] == "target"
        && matches!(comps[len - 1].as_str(), "classes" | "test-classes");
    gradle_match || maven_match
}

fn join_rel_parts(base: &Path, parts: &[String]) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

fn verify_contained_dir_for_discovery(
    root: &Path,
    canon_root: &Path,
    rel_parts: &[String],
) -> std::result::Result<Option<PathBuf>, String> {
    let mut cur = root.to_path_buf();
    let mut active = BTreeSet::new();
    active.insert(canon_root.to_path_buf());
    for part in rel_parts {
        cur.push(part);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("failed to inspect '{}': {err}", cur.display())),
        };
        let canon = if meta.file_type().is_symlink() || meta.is_dir() {
            fs::canonicalize(&cur)
                .map_err(|err| format!("failed to resolve '{}': {err}", cur.display()))?
        } else {
            return Err(format!("project directory '{}' is not a directory", cur.display()));
        };
        if !canon.starts_with(canon_root) {
            return Err(format!(
                "project directory '{}' resolves to '{}' outside build root '{}'",
                cur.display(),
                canon.display(),
                root.display()
            ));
        }
        let target_meta = fs::metadata(&canon)
            .map_err(|err| format!("failed to inspect '{}': {err}", cur.display()))?;
        if !target_meta.is_dir() {
            return Err(format!("project directory '{}' is not a directory", cur.display()));
        }
        if meta.file_type().is_symlink() && !active.insert(canon) {
            return Err(format!(
                "symlink cycle detected at project directory '{}'",
                cur.display()
            ));
        }
    }
    Ok(Some(cur))
}

fn walk_dir_for_class_dirs(
    root: &Path,
    scan_anchor: &Path,
    found: &mut BTreeSet<PathBuf>,
    errors: &mut Vec<(Vec<String>, String)>,
) {
    let walker = WalkDir::new(scan_anchor)
        .into_iter()
        .filter_entry(|e| should_visit_for_class_dir_discovery(scan_anchor, e));
    for item in walker {
        let entry = match item {
            Ok(entry) => entry,
            Err(err) => {
                let err_parts = err
                    .path()
                    .and_then(|p| p.strip_prefix(root).ok())
                    .and_then(path_to_normal_parts)
                    .unwrap_or_default();
                errors.push((err_parts, format!("failed to scan class directories: {err}")));
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            if is_compiled_class_dir_rel(rel)
                && (entry.file_type().is_dir() || entry.file_type().is_symlink())
            {
                found.insert(rel.to_path_buf());
            }
        }
    }
}

fn discover_direct_resolved_project_class_dirs(
    root: &Path,
    canon_root: &Path,
    dir_parts: &[String],
    found: &mut BTreeSet<PathBuf>,
    errors: &mut Vec<(Vec<String>, String)>,
) {
    let proj_abs = match verify_contained_dir_for_discovery(root, canon_root, dir_parts) {
        Ok(Some(path)) => path,
        Ok(None) => return,
        Err(msg) => {
            errors.push((dir_parts.to_vec(), msg));
            return;
        }
    };

    // Walk the resolved projectDir directly before generic `src`/`.rewind` pruning on `root`,
    // while keeping `src`/`.git`/`.gradle`/verifier `.rewind` pruning relative to `proj_abs`.
    if !dir_parts.is_empty() {
        walk_dir_for_class_dirs(root, &proj_abs, found, errors);
    }

    // Also inspect Gradle `build/classes/<lang>/<source_set>` and Maven `target/{classes,test-classes}`
    // directly so symlinked `build/` or `classes/` containers inside a resolved projectDir are
    // discovered or reported if escaping/unreadable.
    let mut build_parts = dir_parts.to_vec();
    build_parts.push("build".to_string());
    if let Ok(Some(_)) = verify_contained_dir_for_discovery(root, canon_root, &build_parts) {
        let mut classes_parts = build_parts;
        classes_parts.push("classes".to_string());
        match verify_contained_dir_for_discovery(root, canon_root, &classes_parts) {
            Ok(Some(_)) => {
                for lang in ["java", "kotlin", "scala"] {
                    let mut lang_parts = classes_parts.clone();
                    lang_parts.push(lang.to_string());
                    match verify_contained_dir_for_discovery(root, canon_root, &lang_parts) {
                        Ok(Some(lang_dir)) => match fs::read_dir(&lang_dir) {
                            Ok(rd) => {
                                for item in rd {
                                    match item {
                                        Ok(entry) => {
                                            let ok_type = entry
                                                .file_type()
                                                .map(|ft| ft.is_dir() || ft.is_symlink())
                                                .unwrap_or(false);
                                            if ok_type {
                                                if let Ok(rel) = entry.path().strip_prefix(root) {
                                                    if is_compiled_class_dir_rel(rel) {
                                                        found.insert(rel.to_path_buf());
                                                    }
                                                }
                                            }
                                        }
                                        Err(err) => errors.push((
                                            lang_parts.clone(),
                                            format!(
                                                "failed to read '{}': {err}",
                                                lang_dir.display()
                                            ),
                                        )),
                                    }
                                }
                            }
                            Err(err) => errors.push((
                                lang_parts,
                                format!("failed to read '{}': {err}", lang_dir.display()),
                            )),
                        },
                        Ok(None) => {}
                        Err(msg) => errors.push((lang_parts, msg)),
                    }
                }
            }
            Ok(None) => {}
            Err(msg) => errors.push((classes_parts, msg)),
        }
    } else if let Err(msg) = verify_contained_dir_for_discovery(root, canon_root, &build_parts) {
        errors.push((build_parts, msg));
    }

    let mut target_parts = dir_parts.to_vec();
    target_parts.push("target".to_string());
    match verify_contained_dir_for_discovery(root, canon_root, &target_parts) {
        Ok(Some(target_dir)) => {
            for sub in ["classes", "test-classes"] {
                let cand = target_dir.join(sub);
                match fs::symlink_metadata(&cand) {
                    Ok(meta) if meta.is_dir() || meta.file_type().is_symlink() => {
                        if let Ok(rel) = cand.strip_prefix(root) {
                            if is_compiled_class_dir_rel(rel) {
                                found.insert(rel.to_path_buf());
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => errors.push((
                        target_parts.clone(),
                        format!("failed to inspect '{}': {err}", cand.display()),
                    )),
                }
            }
        }
        Ok(None) => {}
        Err(msg) => errors.push((target_parts, msg)),
    }
}

fn discover_compiled_class_dirs_with_layout(
    project_dir: &Path,
    layout: Option<&GradleProjectLayout>,
) -> (Vec<PathBuf>, Vec<(Vec<String>, String)>) {
    if !project_dir.is_dir() {
        return (Vec::new(), Vec::new());
    }
    let parsed_layout;
    let resolved_layout = match layout {
        Some(l) => l,
        None => {
            parsed_layout = parse_gradle_settings_layout(project_dir);
            &parsed_layout
        }
    };
    let canon_root =
        fs::canonicalize(project_dir).unwrap_or_else(|_| lexical_absolute(project_dir));

    let mut found = BTreeSet::new();
    let mut errors = Vec::new();
    let mut inspected_proj_dirs = BTreeSet::new();
    for dir_parts in resolved_layout
        .project_to_dir
        .values()
        .chain(resolved_layout.nested_project_to_dir.values())
    {
        if inspected_proj_dirs.insert(dir_parts.clone()) {
            discover_direct_resolved_project_class_dirs(
                project_dir,
                &canon_root,
                dir_parts,
                &mut found,
                &mut errors,
            );
        }
    }

    // Generic walk from `project_dir` discovers convention layouts without `settings.gradle`,
    // while pruning generic `src`/`.git`/`.gradle`/verifier `.rewind` directories.
    walk_dir_for_class_dirs(project_dir, project_dir, &mut found, &mut errors);

    (found.into_iter().collect(), errors)
}

/// Discover compiled class output directories (`build/classes/{java,kotlin,scala}/*`,
/// `target/classes`, `target/test-classes`) relative to `project_dir` in deterministic sorted order.
pub fn discover_compiled_class_dirs(project_dir: &Path) -> Vec<PathBuf> {
    discover_compiled_class_dirs_with_layout(project_dir, None).0
}

fn lowercase_first_ascii(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut out = first.to_ascii_lowercase().to_string();
            out.push_str(chars.as_str());
            out
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeTaskDestKind {
    InsideRoot { rel: PathBuf, canon: PathBuf },
    OutsideOrInvalid(String),
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeTaskDest {
    is_compiler: bool,
    dest: RuntimeTaskDestKind,
}

#[derive(Debug, Default)]
struct GradleProjectLayout {
    /// Maps relative `projectDir` components (e.g. `["modules", "api"]`, or `[]` for root)
    /// to Gradle project path segments (e.g. `["api"]`, or `[]` for root).
    dir_to_project: BTreeMap<Vec<String>, Vec<String>>,
    /// Maps Gradle project path segments (e.g. `["api"]`) to relative `projectDir` components.
    project_to_dir: BTreeMap<Vec<String>, Vec<String>>,
    /// Known nested/included build project directories (e.g. `["buildSrc"]` or `["build-logic"]`)
    /// mapped to their Gradle task path prefixes (e.g. `["buildSrc"]`).
    nested_dir_to_project: BTreeMap<Vec<String>, Vec<String>>,
    nested_project_to_dir: BTreeMap<Vec<String>, Vec<String>>,
    /// Known projects whose `projectDir` could not be resolved inside the workspace root.
    unresolvable_projects: BTreeMap<Vec<String>, String>,
    /// Runtime compiler task destination directories captured from `gradle.taskGraph.whenReady`,
    /// keyed by normalized Gradle task path (e.g. `":app:compileTestJava"`).
    task_dests: BTreeMap<String, RuntimeTaskDest>,
    from_runtime: bool,
    has_settings_file: bool,
}

#[derive(Debug, Default)]
struct EffectiveClassDirs {
    dirs: Vec<PathBuf>,
    unattributed_inc_dirs: Vec<PathBuf>,
    uninspectable_target_projects: Vec<String>,
    uninspectable_compiler_tasks: Vec<String>,
    discovery_errors: Vec<String>,
    layout_divergence_errors: Vec<String>,
}

fn escape_groovy_single_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

fn build_ic_project_dirs_init_script(
    root_out: &Path,
    nested_out: &Path,
    task_dests_out: &Path,
) -> String {
    let root_esc = escape_groovy_single_quoted(&root_out.to_string_lossy());
    let nested_esc = escape_groovy_single_quoted(&nested_out.to_string_lossy());
    let dests_esc = escape_groovy_single_quoted(&task_dests_out.to_string_lossy());
    format!(
        "gradle.settingsEvaluated {{ settings ->\n\
         \x20   def isRoot = (gradle.parent == null)\n\
         \x20   def target = new File(isRoot ? '{root_esc}' : '{nested_esc}')\n\
         \x20   target.parentFile.mkdirs()\n\
         \x20   def lines = new ArrayList<String>()\n\
         \x20   def buildPrefix = isRoot ? '' : (':' + settings.rootProject.name)\n\
         \x20   def visit\n\
         \x20   visit = {{ desc ->\n\
         \x20       def projPath = isRoot ? desc.path : (desc.path == ':' ? buildPrefix : buildPrefix + desc.path)\n\
         \x20       lines.add(projPath + '\\t' + desc.projectDir.canonicalPath)\n\
         \x20       for (child in desc.children) {{\n\
         \x20           visit(child)\n\
         \x20       }}\n\
         \x20   }}\n\
         \x20   visit(settings.rootProject)\n\
         \x20   def payload = lines.join('\\n') + '\\n'\n\
         \x20   if (isRoot) {{\n\
         \x20       target.setText(payload, 'UTF-8')\n\
         \x20   }} else {{\n\
         \x20       target.append(payload, 'UTF-8')\n\
         \x20   }}\n\
         }}\n\
         gradle.taskGraph.whenReady {{ graph ->\n\
         \x20   def isRoot = (gradle.parent == null)\n\
         \x20   def destTarget = new File('{dests_esc}')\n\
         \x20   destTarget.parentFile.mkdirs()\n\
         \x20   def buildPrefix = ''\n\
         \x20   def g = gradle\n\
         \x20   while (g.parent != null) {{\n\
         \x20       buildPrefix = ':' + g.rootProject.name + buildPrefix\n\
         \x20       g = g.parent\n\
         \x20   }}\n\
         \x20   def destLines = new ArrayList<String>()\n\
         \x20   for (t in graph.allTasks) {{\n\
         \x20       def rawPath = t.path ?: ''\n\
         \x20       def taskPath = isRoot ? rawPath : (rawPath.startsWith(':') ? buildPrefix + rawPath : buildPrefix + ':' + rawPath)\n\
         \x20       def isCompiler = (t instanceof org.gradle.api.tasks.compile.AbstractCompile)\n\
         \x20       if (!isCompiler) {{\n\
         \x20           def cls = t.class.name\n\
         \x20           if (cls.contains('KotlinCompile') || cls.contains('KotlinJvmCompile')) {{\n\
         \x20               isCompiler = true\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20       def destPath = ''\n\
         \x20       if (isCompiler) {{\n\
         \x20           try {{\n\
         \x20               if (t.hasProperty('destinationDirectory')) {{\n\
         \x20                   def dp = t.destinationDirectory\n\
         \x20                   if (dp instanceof org.gradle.api.file.DirectoryProperty || dp instanceof org.gradle.api.provider.Provider) {{\n\
         \x20                       def dirVal = dp.getOrNull()\n\
         \x20                       if (dirVal instanceof org.gradle.api.file.FileSystemLocation) {{\n\
         \x20                           destPath = dirVal.asFile.canonicalPath\n\
         \x20                       }} else if (dirVal instanceof File) {{\n\
         \x20                           destPath = dirVal.canonicalPath\n\
         \x20                       }}\n\
         \x20                   }} else if (dp instanceof File) {{\n\
         \x20                       destPath = dp.canonicalPath\n\
         \x20                   }}\n\
         \x20               }}\n\
         \x20           }} catch (Throwable ignored) {{}}\n\
         \x20           if (!destPath) {{\n\
         \x20               try {{\n\
         \x20                   if (t.hasProperty('destinationDir')) {{\n\
         \x20                       def df = t.destinationDir\n\
         \x20                       if (df instanceof File) {{\n\
         \x20                           destPath = df.canonicalPath\n\
         \x20                       }}\n\
         \x20                   }}\n\
         \x20               }} catch (Throwable ignored) {{}}\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20       if (isCompiler || destPath) {{\n\
         \x20           destLines.add(taskPath + '\\t' + destPath + '\\t' + (isCompiler ? '1' : '0'))\n\
         \x20       }}\n\
         \x20   }}\n\
         \x20   if (!destLines.isEmpty()) {{\n\
         \x20       def destPayload = destLines.join('\\n') + '\\n'\n\
         \x20       synchronized (destTarget.canonicalPath.intern()) {{\n\
         \x20           destTarget.append(destPayload, 'UTF-8')\n\
         \x20       }}\n\
         \x20   }}\n\
         }}\n"
    )
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let abs = lexical_absolute(path);
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = fs::canonicalize(parent) {
            for part in tail.iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    abs
}

fn normalize_gradle_task_path(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        None
    } else if t.starts_with(':') {
        Some(t.to_string())
    } else {
        Some(format!(":{t}"))
    }
}

fn parse_gradle_project_path_parts(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed == ":" {
        return Some(Vec::new());
    }
    let body = trimmed.strip_prefix(':').unwrap_or(trimmed);
    if body.is_empty() {
        return None;
    }
    let parts: Vec<String> = body.split(':').map(ToString::to_string).collect();
    if parts.iter().any(|s| s.is_empty()) {
        None
    } else {
        Some(parts)
    }
}

fn path_to_normal_parts(rel: &Path) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts)
}

fn normalize_rel_dir_parts(raw: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for seg in raw.trim().split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other.to_string()),
        }
    }
    Some(parts)
}

fn parse_runtime_project_dirs_files(
    build_root: &Path,
    root_file: &Path,
    nested_file: &Path,
    task_dests_file: &Path,
) -> Option<GradleProjectLayout> {
    let content = fs::read_to_string(root_file).ok()?;
    let canon_root = fs::canonicalize(build_root).unwrap_or_else(|_| lexical_absolute(build_root));
    let mut layout = GradleProjectLayout {
        from_runtime: true,
        has_settings_file: build_root.join("settings.gradle").is_file()
            || build_root.join("settings.gradle.kts").is_file(),
        ..Default::default()
    };

    let parse_lines = |layout: &mut GradleProjectLayout, txt: &str, nested: bool| {
        for line in txt.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let Some((proj_path, raw_dir)) = line.split_once('\t') else {
                continue;
            };
            let Some(proj_parts) = parse_gradle_project_path_parts(proj_path) else {
                continue;
            };
            let abs_dir = Path::new(raw_dir);
            let norm_dir = canonicalize_best_effort(abs_dir);
            let Ok(rel) = norm_dir.strip_prefix(&canon_root) else {
                if !nested {
                    layout.unresolvable_projects.insert(
                        proj_parts,
                        format!(
                            "resolved projectDir '{}' lies outside workspace root '{}'",
                            norm_dir.display(),
                            canon_root.display()
                        ),
                    );
                }
                continue;
            };
            let Some(dir_parts) = path_to_normal_parts(rel) else {
                if !nested {
                    layout.unresolvable_projects.insert(
                        proj_parts,
                        format!(
                            "resolved projectDir '{}' could not be normalized within workspace root",
                            norm_dir.display()
                        ),
                    );
                }
                continue;
            };
            if nested {
                layout
                    .nested_dir_to_project
                    .insert(dir_parts.clone(), proj_parts.clone());
                layout.nested_project_to_dir.insert(proj_parts, dir_parts);
            } else {
                layout
                    .dir_to_project
                    .insert(dir_parts.clone(), proj_parts.clone());
                layout.project_to_dir.insert(proj_parts, dir_parts);
            }
        }
    };

    parse_lines(&mut layout, &content, false);
    if layout.project_to_dir.is_empty() {
        return None;
    }
    if let Ok(nested_txt) = fs::read_to_string(nested_file) {
        parse_lines(&mut layout, &nested_txt, true);
    }
    if let Ok(dests_txt) = fs::read_to_string(task_dests_file) {
        for line in dests_txt.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let mut fields = line.split('\t');
            let Some(raw_task) = fields.next() else {
                continue;
            };
            let Some(raw_dest) = fields.next() else {
                continue;
            };
            let is_compiler = fields
                .next()
                .map(|flag| flag == "1" || flag.eq_ignore_ascii_case("true"))
                .unwrap_or(true);
            let Some(task_path) = normalize_gradle_task_path(raw_task) else {
                continue;
            };
            let trimmed_dest = raw_dest.trim();
            if trimmed_dest.is_empty() {
                if is_compiler {
                    layout.task_dests.insert(
                        task_path,
                        RuntimeTaskDest {
                            is_compiler: true,
                            dest: RuntimeTaskDestKind::Missing,
                        },
                    );
                }
                continue;
            }
            let abs_dest = Path::new(trimmed_dest);
            let norm_dest = canonicalize_best_effort(abs_dest);
            let dest = match norm_dest.strip_prefix(&canon_root) {
                Ok(rel) => match path_to_normal_parts(rel) {
                    Some(parts) if !parts.is_empty() => RuntimeTaskDestKind::InsideRoot {
                        rel: join_rel_parts(Path::new(""), &parts),
                        canon: norm_dest,
                    },
                    _ => RuntimeTaskDestKind::OutsideOrInvalid(format!(
                        "resolved output dir '{}' could not be normalized as a subdirectory inside '{}'",
                        norm_dest.display(),
                        canon_root.display()
                    )),
                },
                Err(_) => RuntimeTaskDestKind::OutsideOrInvalid(format!(
                    "resolved output dir '{}' lies outside workspace root '{}'",
                    norm_dest.display(),
                    canon_root.display()
                )),
            };
            layout
                .task_dests
                .insert(task_path, RuntimeTaskDest { is_compiler, dest });
        }
    }
    Some(layout)
}

fn strip_gradle_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let quote = bytes[i];
            let triple =
                i + 2 < bytes.len() && bytes[i + 1] == quote && bytes[i + 2] == quote;
            if triple {
                out.push_str(&src[i..i + 3]);
                i += 3;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                        out.push_str(&src[i..i + 1 + ch_len]);
                        i += 1 + ch_len;
                    } else if i + 2 < bytes.len()
                        && bytes[i] == quote
                        && bytes[i + 1] == quote
                        && bytes[i + 2] == quote
                    {
                        out.push_str(&src[i..i + 3]);
                        i += 3;
                        break;
                    } else {
                        let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
                        out.push_str(&src[i..i + ch_len]);
                        i += ch_len;
                    }
                }
            } else {
                out.push(quote as char);
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                        out.push_str(&src[i..i + 1 + ch_len]);
                        i += 1 + ch_len;
                    } else if bytes[i] == quote {
                        out.push(quote as char);
                        i += 1;
                        break;
                    } else {
                        let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
                        out.push_str(&src[i..i + ch_len]);
                        i += ch_len;
                    }
                }
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&src[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_horiz_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\r') {
        i += 1;
    }
    i
}

fn parse_quoted_literal_at(src: &str, pos: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    let quote = *bytes.get(pos)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let mut out = String::new();
    let mut i = pos + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'n' => out.push('\n'),
                b't' => out.push('\t'),
                b'r' => out.push('\r'),
                b'\\' | b'\'' | b'"' | b'$' => out.push(next as char),
                _ => {
                    out.push('\\');
                    let ch = src[i + 1..].chars().next()?;
                    out.push(ch);
                    i += 1 + ch.len_utf8();
                    continue;
                }
            }
            i += 2;
        } else if bytes[i] == quote {
            return Some((out, i + 1));
        } else {
            let ch = src[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

fn next_char_len(s: &str, i: usize) -> usize {
    s[i..].chars().next().map_or(1, char::len_utf8)
}

fn extract_balanced_parens(src: &str, open_paren_pos: usize) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(open_paren_pos) != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_paren_pos;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            if let Some((_, next)) = parse_quoted_literal_at(src, i) {
                i = next;
                continue;
            }
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&src[open_paren_pos + 1..i], i + 1));
                }
            }
            _ => {}
        }
        i += next_char_len(src, i);
    }
    None
}

fn parse_single_static_string_expr(expr: &str) -> Option<String> {
    let trimmed = expr.trim();
    let (lit, end) = parse_quoted_literal_at(trimmed, 0)?;
    if end != trimmed.len() || lit.contains('$') {
        return None;
    }
    Some(lit)
}

fn split_top_level_comma_args(inner: &str) -> Vec<&str> {
    let bytes = inner.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            if let Some((_, next)) = parse_quoted_literal_at(inner, i) {
                i = next;
                continue;
            }
        }
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += next_char_len(inner, i);
    }
    out.push(&inner[start..]);
    out
}

fn parse_gradle_dir_expr(expr: &str) -> Option<Vec<String>> {
    let mut s = expr.trim();
    loop {
        let stripped = s
            .strip_suffix(".canonicalFile")
            .or_else(|| s.strip_suffix(".absoluteFile"))
            .map(str::trim);
        match stripped {
            Some(next) => s = next,
            None => break,
        }
    }

    let raw_rel = if let Some(rest) = s
        .strip_prefix("file")
        .filter(|r| r.starts_with(char::is_whitespace) || r.starts_with('('))
    {
        let rest = rest.trim_start();
        let (inner, after) = extract_balanced_parens(rest, 0)?;
        if !rest[after..].trim().is_empty() {
            return None;
        }
        parse_single_static_string_expr(inner)?
    } else if let Some(rest) = s
        .strip_prefix("new File")
        .or_else(|| s.strip_prefix("File"))
        .filter(|r| r.starts_with(char::is_whitespace) || r.starts_with('('))
    {
        let rest = rest.trim_start();
        let (inner, after) = extract_balanced_parens(rest, 0)?;
        if !rest[after..].trim().is_empty() {
            return None;
        }
        let args = split_top_level_comma_args(inner);
        match args.as_slice() {
            [single] => parse_single_static_string_expr(single)?,
            [base, rel]
                if matches!(
                    base.trim(),
                    "rootDir" | "settingsDir" | "rootProject.projectDir" | "projectDir"
                ) =>
            {
                parse_single_static_string_expr(rel)?
            }
            _ => return None,
        }
    } else if let Some(rest) = s
        .strip_prefix("layout.settingsDirectory.dir")
        .or_else(|| s.strip_prefix("layout.rootDirectory.dir"))
    {
        let rest = rest.trim_start();
        let (inner, after) = extract_balanced_parens(rest, 0)?;
        if rest[after..].trim() != ".asFile" {
            return None;
        }
        parse_single_static_string_expr(inner)?
    } else if let Some(rest) = s
        .strip_prefix("rootDir.toPath().resolve")
        .or_else(|| s.strip_prefix("settingsDir.toPath().resolve"))
        .or_else(|| s.strip_prefix("rootProject.projectDir.toPath().resolve"))
    {
        let rest = rest.trim_start();
        let (inner, after) = extract_balanced_parens(rest, 0)?;
        if rest[after..].trim() != ".toFile()" {
            return None;
        }
        parse_single_static_string_expr(inner)?
    } else {
        return None;
    };

    normalize_rel_dir_parts(&raw_rel)
}

fn extract_include_literals(span: &str) -> (Vec<String>, bool) {
    let bytes = span.as_bytes();
    let mut literals = Vec::new();
    let mut dynamic = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            if let Some((lit, next)) = parse_quoted_literal_at(span, i) {
                if lit.contains('$') {
                    dynamic = true;
                } else {
                    literals.push(lit);
                }
                i = next;
                continue;
            }
            dynamic = true;
            break;
        }
        if bytes[i].is_ascii_whitespace() || matches!(bytes[i], b',' | b'\\' | b'(' | b')') {
            i += 1;
            continue;
        }
        // Unquoted token inside include(...) suggests variable/expression.
        dynamic = true;
        i += next_char_len(span, i);
    }
    (literals, dynamic)
}

fn extract_groovy_rhs_expr(src: &str, start: usize) -> (&str, usize) {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut depth = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            if let Some((_, next)) = parse_quoted_literal_at(src, i) {
                i = next;
                continue;
            }
        }
        match bytes[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => return (&src[start..i], i + 1),
            b'\n' if depth == 0 => {
                let prev = src[start..i].trim_end();
                if !(prev.ends_with(',') || prev.ends_with('\\') || prev.ends_with('.')) {
                    return (&src[start..i], i + 1);
                }
            }
            _ => {}
        }
        i += next_char_len(src, i);
    }
    (&src[start..], bytes.len())
}

fn extract_groovy_unparen_arg_span(src: &str, start: usize) -> (&str, usize) {
    let bytes = src.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            if let Some((_, next)) = parse_quoted_literal_at(src, i) {
                i = next;
                continue;
            }
        }
        match bytes[i] {
            b';' => return (&src[start..i], i + 1),
            b'\n' => {
                let prev = src[start..i].trim_end();
                if !(prev.ends_with(',') || prev.ends_with('\\')) {
                    return (&src[start..i], i + 1);
                }
            }
            _ => {}
        }
        i += next_char_len(src, i);
    }
    (&src[start..], bytes.len())
}

fn parse_gradle_settings_layout(project_root: &Path) -> GradleProjectLayout {
    let settings_path = ["settings.gradle", "settings.gradle.kts"]
        .into_iter()
        .map(|name| project_root.join(name))
        .find(|p| p.is_file());
    let Some(settings_path) = settings_path else {
        return GradleProjectLayout::default();
    };
    let Ok(raw_text) = fs::read_to_string(&settings_path) else {
        return GradleProjectLayout {
            has_settings_file: true,
            ..Default::default()
        };
    };

    let stripped = strip_gradle_comments(&raw_text);
    let bytes = stripped.as_bytes();
    let mut layout = GradleProjectLayout {
        has_settings_file: true,
        ..Default::default()
    };
    layout.project_to_dir.insert(Vec::new(), Vec::new());

    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            if let Some((_, next)) = parse_quoted_literal_at(&stripped, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        let prev_is_ident = stripped[..i]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.');
        if !prev_is_ident {
            if stripped[i..].starts_with("includeBuild") {
                let after_kw = i + "includeBuild".len();
                let next_ws = skip_horiz_ws(bytes, after_kw);
                if next_ws < bytes.len() && (bytes[next_ws] == b'(' || next_ws > after_kw) {
                    let (span, end_pos) = if bytes[next_ws] == b'(' {
                        extract_balanced_parens(&stripped, next_ws)
                            .unwrap_or((&stripped[next_ws..], bytes.len()))
                    } else {
                        extract_groovy_unparen_arg_span(&stripped, next_ws)
                    };
                    let (lits, _) = extract_include_literals(span);
                    for lit in lits {
                        if let Some(dir_parts) = normalize_rel_dir_parts(&lit) {
                            if let Some(leaf) = dir_parts.last().cloned() {
                                layout
                                    .nested_dir_to_project
                                    .insert(dir_parts.clone(), vec![leaf.clone()]);
                                layout.nested_project_to_dir.insert(vec![leaf], dir_parts);
                            }
                        }
                    }
                    i = end_pos;
                    continue;
                }
            } else if stripped[i..].starts_with("include") {
                let after_kw = i + "include".len();
                let next_ws = skip_horiz_ws(bytes, after_kw);
                let boundary_ok = after_kw == bytes.len()
                    || !is_ident_byte(bytes[after_kw]);
                if boundary_ok
                    && next_ws < bytes.len()
                    && (bytes[next_ws] == b'(' || next_ws > after_kw)
                {
                    let (span, end_pos) = if bytes[next_ws] == b'(' {
                        extract_balanced_parens(&stripped, next_ws)
                            .unwrap_or((&stripped[next_ws..], bytes.len()))
                    } else {
                        extract_groovy_unparen_arg_span(&stripped, next_ws)
                    };
                    let (lits, _dyn) = extract_include_literals(span);
                    for lit in lits {
                        if let Some(proj_parts) = parse_gradle_project_path_parts(&lit) {
                            for k in 1..=proj_parts.len() {
                                let prefix = proj_parts[..k].to_vec();
                                layout
                                    .project_to_dir
                                    .entry(prefix.clone())
                                    .or_insert(prefix);
                            }
                        }
                    }
                    i = end_pos;
                    continue;
                }
            } else if let Some((kw, kw_len)) = if stripped[i..].starts_with("findProject") {
                Some(("findProject", "findProject".len()))
            } else if stripped[i..].starts_with("project") {
                Some(("project", "project".len()))
            } else {
                None
            } {
                let after_kw = i + kw_len;
                let after_ws = skip_ws(bytes, after_kw);
                if after_ws < bytes.len() && bytes[after_ws] == b'(' {
                    if let Some((proj_arg, after_paren)) =
                        extract_balanced_parens(&stripped, after_ws)
                    {
                        if let Some(proj_str) = parse_single_static_string_expr(proj_arg) {
                            if let Some(proj_parts) = parse_gradle_project_path_parts(&proj_str) {
                                let mut cur = skip_ws(bytes, after_paren);
                                if bytes.get(cur) == Some(&b'?') {
                                    cur += 1;
                                } else if stripped[cur..].starts_with("!!") {
                                    cur += 2;
                                }
                                cur = skip_ws(bytes, cur);
                                if bytes.get(cur) == Some(&b'.') {
                                    cur = skip_ws(bytes, cur + 1);
                                    if stripped[cur..].starts_with("projectDir") {
                                        let after_pd = cur + "projectDir".len();
                                        let eq_pos = skip_ws(bytes, after_pd);
                                        if eq_pos < bytes.len()
                                            && bytes[eq_pos] == b'='
                                            && bytes.get(eq_pos + 1) != Some(&b'=')
                                        {
                                            let (rhs, end_pos) =
                                                extract_groovy_rhs_expr(&stripped, eq_pos + 1);
                                            if let Some(dir_parts) = parse_gradle_dir_expr(rhs) {
                                                layout.unresolvable_projects.remove(&proj_parts);
                                                layout.project_to_dir.insert(proj_parts, dir_parts);
                                            } else if kw == "project"
                                                || layout.project_to_dir.contains_key(&proj_parts)
                                            {
                                                layout.project_to_dir.remove(&proj_parts);
                                                layout.unresolvable_projects.insert(
                                                    proj_parts,
                                                    format!(
                                                        "projectDir expression `{}` could not be resolved inside workspace root",
                                                        rhs.trim()
                                                    ),
                                                );
                                            }
                                            i = end_pos;
                                            continue;
                                        }
                                    } else if stripped[cur..].starts_with("setProjectDir") {
                                        let after_spd = cur + "setProjectDir".len();
                                        let lp_pos = skip_ws(bytes, after_spd);
                                        if lp_pos < bytes.len() && bytes[lp_pos] == b'(' {
                                            if let Some((arg_inner, end_pos)) =
                                                extract_balanced_parens(&stripped, lp_pos)
                                            {
                                                if let Some(dir_parts) =
                                                    parse_gradle_dir_expr(arg_inner)
                                                {
                                                    layout
                                                        .unresolvable_projects
                                                        .remove(&proj_parts);
                                                    layout
                                                        .project_to_dir
                                                        .insert(proj_parts, dir_parts);
                                                } else if kw == "project"
                                                    || layout
                                                        .project_to_dir
                                                        .contains_key(&proj_parts)
                                                {
                                                    layout.project_to_dir.remove(&proj_parts);
                                                    layout.unresolvable_projects.insert(
                                                        proj_parts,
                                                        format!(
                                                            "setProjectDir expression `{}` could not be resolved inside workspace root",
                                                            arg_inner.trim()
                                                        ),
                                                    );
                                                }
                                                i = end_pos;
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        i += next_char_len(&stripped, i);
    }

    for (proj_parts, dir_parts) in &layout.project_to_dir {
        layout
            .dir_to_project
            .insert(dir_parts.clone(), proj_parts.clone());
    }
    layout
}

fn has_gradle_build_script(inc_root: &Path, clean_root: &Path, dir_parts: &[String]) -> bool {
    for root in [clean_root, inc_root] {
        let mut dir = root.to_path_buf();
        for part in dir_parts {
            dir.push(part);
        }
        if dir.join("build.gradle").is_file() || dir.join("build.gradle.kts").is_file() {
            return true;
        }
    }
    false
}

fn dir_contains_class_files(root: &Path, rel_dir: &Path) -> bool {
    let mut files = BTreeMap::new();
    let mut scan_errors = Vec::new();
    let mut blocked_paths = BTreeSet::new();
    let present = collect_class_files_with_blocked(
        root,
        rel_dir,
        &mut files,
        &mut scan_errors,
        &mut blocked_paths,
    );
    present && (!files.is_empty() || !scan_errors.is_empty())
}

fn parse_gradle_class_dir_components(rel: &Path) -> Option<(Vec<String>, String, String)> {
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let len = comps.len();
    if len >= 4
        && comps[len - 4] == "build"
        && comps[len - 3] == "classes"
        && matches!(comps[len - 2].as_str(), "java" | "kotlin" | "scala")
    {
        Some((
            comps[..len - 4].to_vec(),
            comps[len - 2].clone(),
            comps[len - 1].clone(),
        ))
    } else {
        None
    }
}

fn parse_task_project_and_name(task_spec: &str) -> Option<(Option<Vec<&str>>, &str)> {
    let trimmed = task_spec.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if let Some(after_colon) = trimmed.strip_prefix(':') {
        let mut segs: Vec<&str> = after_colon.split(':').collect();
        let task_name = segs.pop()?;
        if task_name.is_empty() || segs.iter().any(|s| s.is_empty()) {
            return None;
        }
        Some((Some(segs), task_name))
    } else if trimmed.contains(':') {
        let mut segs: Vec<&str> = trimmed.split(':').collect();
        let task_name = segs.pop()?;
        if task_name.is_empty() || segs.iter().any(|s| s.is_empty()) {
            return None;
        }
        Some((Some(segs), task_name))
    } else {
        Some((None, trimmed))
    }
}

fn task_matches_gradle_class_dir(
    task_spec: &str,
    project_parts: &[String],
    lang: &str,
    source_set: &str,
) -> bool {
    let Some((task_proj, task_name)) = parse_task_project_and_name(task_spec) else {
        return false;
    };
    if let Some(tp) = task_proj {
        if tp.len() != project_parts.len()
            || !tp
                .iter()
                .zip(project_parts.iter())
                .all(|(a, b)| *a == b.as_str())
        {
            return false;
        }
    }

    if let Some(rest) = task_name.strip_prefix("compile") {
        for (suffix, expected_lang) in [("Java", "java"), ("Kotlin", "kotlin"), ("Scala", "scala")] {
            if let Some(set_pascal) = rest.strip_suffix(suffix) {
                if lang != expected_lang {
                    return false;
                }
                let target_set = if set_pascal.is_empty() {
                    "main".to_string()
                } else {
                    lowercase_first_ascii(set_pascal)
                };
                return source_set == target_set;
            }
        }
        return false;
    }

    if task_name == "classes" {
        return source_set == "main";
    }
    if let Some(set_prefix) = task_name.strip_suffix("Classes") {
        if !set_prefix.is_empty() {
            return source_set == lowercase_first_ascii(set_prefix);
        }
    }

    match task_name {
        "jar" | "assemble" | "bootJar" | "shadowJar" => source_set == "main",
        "test" => source_set == "main" || source_set == "test",
        "check" | "build" => true,
        _ => false,
    }
}

fn resolve_target_project_is_known(
    tp: &[&str],
    layout: &GradleProjectLayout,
    inc_root: &Path,
    clean_root: &Path,
    clean_dirs: &BTreeSet<PathBuf>,
) -> bool {
    if tp.is_empty() {
        return true;
    }
    let tp_vec: Vec<String> = tp.iter().map(|s| (*s).to_string()).collect();
    if layout.unresolvable_projects.contains_key(&tp_vec) {
        return false;
    }
    if layout.from_runtime || layout.has_settings_file {
        if layout.project_to_dir.contains_key(&tp_vec)
            || layout.nested_project_to_dir.contains_key(&tp_vec)
        {
            return true;
        }
        return !layout.from_runtime
            && tp_vec.as_slice() == ["buildSrc"]
            && has_gradle_build_script(inc_root, clean_root, &tp_vec);
    }
    has_gradle_build_script(inc_root, clean_root, &tp_vec)
        || clean_dirs.iter().any(|d| {
            parse_gradle_class_dir_components(d)
                .is_some_and(|(parts, _, _)| parts == tp_vec)
        })
}

fn format_gradle_project_path(parts: &[String]) -> String {
    if parts.is_empty() {
        ":".to_string()
    } else {
        format!(":{}", parts.join(":"))
    }
}

fn is_direct_compiler_task_name(task_name: &str) -> bool {
    if let Some(rest) = task_name.strip_prefix("compile") {
        ["Java", "Kotlin", "Scala"]
            .iter()
            .any(|suffix| rest.ends_with(suffix))
    } else {
        false
    }
}

fn is_class_producing_or_lifecycle_task_name(task_name: &str) -> bool {
    is_direct_compiler_task_name(task_name)
        || task_name == "classes"
        || task_name
            .strip_suffix("Classes")
            .is_some_and(|prefix| !prefix.is_empty())
        || matches!(
            task_name,
            "jar" | "assemble" | "bootJar" | "shadowJar" | "test" | "check" | "build"
        )
}

fn resolve_dir_parts_for_project(
    tp_vec: &[String],
    layout: &GradleProjectLayout,
    inc_root: &Path,
    clean_root: &Path,
) -> Option<Vec<String>> {
    if tp_vec.is_empty() {
        return Some(Vec::new());
    }
    if layout.unresolvable_projects.contains_key(tp_vec) {
        return None;
    }
    if let Some(dir_parts) = layout.project_to_dir.get(tp_vec) {
        return Some(dir_parts.clone());
    }
    if let Some(dir_parts) = layout.nested_project_to_dir.get(tp_vec) {
        return Some(dir_parts.clone());
    }
    if (!layout.from_runtime && !layout.has_settings_file
        || (!layout.from_runtime && tp_vec == ["buildSrc"]))
        && has_gradle_build_script(inc_root, clean_root, tp_vec)
    {
        return Some(tp_vec.to_vec());
    }
    None
}

fn has_unqualified_matcher_for(task_matchers: &[String], lang: &str, source_set: &str) -> bool {
    task_matchers.iter().any(|t| {
        matches!(parse_task_project_and_name(t), Some((None, _)))
            && task_matches_gradle_class_dir(t, &[], lang, source_set)
    })
}

fn dir_has_discovery_error(
    dir_rel: &Path,
    clean_discovery_errors: &[(Vec<String>, String)],
    inc_discovery_errors: &[(Vec<String>, String)],
) -> bool {
    let Some(dir_parts) = path_to_normal_parts(dir_rel) else {
        return true;
    };
    clean_discovery_errors
        .iter()
        .chain(inc_discovery_errors.iter())
        .any(|(err_parts, _)| dir_parts.starts_with(err_parts.as_slice()))
}

fn dir_matches_compiler_task(
    d: &Path,
    task_spec: &str,
    layout: &GradleProjectLayout,
    inc_root: &Path,
    clean_root: &Path,
) -> bool {
    let Some((dir_parts, lang, source_set)) = parse_gradle_class_dir_components(d) else {
        return false;
    };
    let proj_opt = if dir_parts.is_empty() {
        Some(Vec::new())
    } else if let Some(proj) = layout.dir_to_project.get(&dir_parts) {
        Some(proj.clone())
    } else if let Some(nested_proj) = layout.nested_dir_to_project.get(&dir_parts) {
        Some(nested_proj.clone())
    } else if has_gradle_build_script(inc_root, clean_root, &dir_parts) {
        Some(dir_parts.clone())
    } else {
        None
    };
    let Some(proj_parts) = proj_opt else {
        return false;
    };
    task_matches_gradle_class_dir(task_spec, &proj_parts, &lang, &source_set)
}

fn runtime_task_dest_matches_dir(
    layout: &GradleProjectLayout,
    task_spec: &str,
    dir_rel: &Path,
    build_root: &Path,
) -> bool {
    let Some(norm_task) = normalize_gradle_task_path(task_spec) else {
        return false;
    };
    let Some(rt) = layout.task_dests.get(&norm_task) else {
        return false;
    };
    match &rt.dest {
        RuntimeTaskDestKind::InsideRoot { rel, canon } => {
            dir_rel == rel || canonicalize_best_effort(&build_root.join(dir_rel)) == *canon
        }
        RuntimeTaskDestKind::OutsideOrInvalid(_) | RuntimeTaskDestKind::Missing => false,
    }
}

fn describe_project_dir_parts(parts: Option<&Vec<String>>) -> String {
    match parts {
        None => "<missing>".to_string(),
        Some(p) if p.is_empty() => ".".to_string(),
        Some(p) => p.join("/"),
    }
}

fn describe_runtime_task_dest(dest: &RuntimeTaskDestKind) -> String {
    match dest {
        RuntimeTaskDestKind::InsideRoot { rel, .. } => format!("'{}'", to_posix_path(rel)),
        RuntimeTaskDestKind::OutsideOrInvalid(reason) => format!("<invalid: {reason}>"),
        RuntimeTaskDestKind::Missing => "<missing>".to_string(),
    }
}

fn reconcile_runtime_layouts(
    inc_rt: &GradleProjectLayout,
    clean_rt: &GradleProjectLayout,
) -> (Vec<String>, Vec<(String, PathBuf)>) {
    let mut errors = Vec::new();
    let mut agreed_compiler_dests = Vec::new();

    let all_projs: BTreeSet<&Vec<String>> = inc_rt
        .project_to_dir
        .keys()
        .chain(clean_rt.project_to_dir.keys())
        .collect();
    for proj in all_projs {
        let inc_dir = inc_rt.project_to_dir.get(proj);
        let clean_dir = clean_rt.project_to_dir.get(proj);
        if inc_dir != clean_dir {
            errors.push(format!(
                "Gradle project '{}' directory diverged between incremental ('{}') and clean ('{}')",
                format_gradle_project_path(proj),
                describe_project_dir_parts(inc_dir),
                describe_project_dir_parts(clean_dir),
            ));
        }
    }

    let all_nested: BTreeSet<&Vec<String>> = inc_rt
        .nested_project_to_dir
        .keys()
        .chain(clean_rt.nested_project_to_dir.keys())
        .collect();
    for proj in all_nested {
        let inc_dir = inc_rt.nested_project_to_dir.get(proj);
        let clean_dir = clean_rt.nested_project_to_dir.get(proj);
        if inc_dir != clean_dir {
            errors.push(format!(
                "nested Gradle project '{}' directory diverged between incremental ('{}') and clean ('{}')",
                format_gradle_project_path(proj),
                describe_project_dir_parts(inc_dir),
                describe_project_dir_parts(clean_dir),
            ));
        }
    }

    let inc_unres: BTreeSet<&Vec<String>> = inc_rt.unresolvable_projects.keys().collect();
    let clean_unres: BTreeSet<&Vec<String>> = clean_rt.unresolvable_projects.keys().collect();
    if inc_unres != clean_unres {
        errors.push(format!(
            "unresolvable Gradle project set diverged between incremental ([{}]) and clean ([{}])",
            inc_unres
                .iter()
                .map(|p| format_gradle_project_path(p))
                .collect::<Vec<_>>()
                .join(", "),
            clean_unres
                .iter()
                .map(|p| format_gradle_project_path(p))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }

    let all_tasks: BTreeSet<&String> = inc_rt
        .task_dests
        .keys()
        .chain(clean_rt.task_dests.keys())
        .collect();
    for task_path in all_tasks {
        match (
            inc_rt.task_dests.get(task_path),
            clean_rt.task_dests.get(task_path),
        ) {
            (Some(inc_td), Some(clean_td)) => {
                if inc_td.is_compiler != clean_td.is_compiler {
                    errors.push(format!(
                        "task '{task_path}' compiler classification diverged between incremental ({}) and clean ({})",
                        inc_td.is_compiler, clean_td.is_compiler
                    ));
                    continue;
                }
                if !inc_td.is_compiler {
                    continue;
                }
                match (&inc_td.dest, &clean_td.dest) {
                    (
                        RuntimeTaskDestKind::InsideRoot { rel: inc_rel, .. },
                        RuntimeTaskDestKind::InsideRoot { rel: clean_rel, .. },
                    ) => {
                        if inc_rel != clean_rel {
                            errors.push(format!(
                                "compiler task '{task_path}' destination diverged between incremental ('{}') and clean ('{}')",
                                to_posix_path(inc_rel),
                                to_posix_path(clean_rel)
                            ));
                        } else {
                            agreed_compiler_dests.push((task_path.clone(), clean_rel.clone()));
                        }
                    }
                    (
                        RuntimeTaskDestKind::OutsideOrInvalid(_),
                        RuntimeTaskDestKind::OutsideOrInvalid(_),
                    )
                    | (RuntimeTaskDestKind::Missing, RuntimeTaskDestKind::Missing) => {}
                    (inc_dest, clean_dest) => {
                        errors.push(format!(
                            "compiler task '{task_path}' destination diverged between incremental ({}) and clean ({})",
                            describe_runtime_task_dest(inc_dest),
                            describe_runtime_task_dest(clean_dest),
                        ));
                    }
                }
            }
            (Some(td), None) => {
                if td.is_compiler {
                    errors.push(format!(
                        "compiler task '{task_path}' runtime destination was captured for incremental build ({}) but missing in clean build",
                        describe_runtime_task_dest(&td.dest)
                    ));
                }
            }
            (None, Some(td)) => {
                if td.is_compiler {
                    errors.push(format!(
                        "compiler task '{task_path}' runtime destination was captured for clean build ({}) but missing in incremental build",
                        describe_runtime_task_dest(&td.dest)
                    ));
                }
            }
            (None, None) => unreachable!(),
        }
    }

    (errors, agreed_compiler_dests)
}

fn reconcile_task_outcomes(
    inc_outcomes: &BTreeMap<String, String>,
    clean_outcomes: &BTreeMap<String, String>,
    inc_rt: Option<&GradleProjectLayout>,
    clean_rt: Option<&GradleProjectLayout>,
) -> Vec<String> {
    let mut errors = Vec::new();
    if inc_outcomes.is_empty() != clean_outcomes.is_empty() {
        let missing_side = if inc_outcomes.is_empty() {
            "incremental"
        } else {
            "clean"
        };
        errors.push(format!(
            "{missing_side} build output omitted Gradle task outcome lines while the other invocation reported them"
        ));
        return errors;
    }
    if inc_outcomes.is_empty() {
        return errors;
    }

    let all_tasks: BTreeSet<&String> = inc_outcomes.keys().chain(clean_outcomes.keys()).collect();
    for task_path in all_tasks {
        let parsed = parse_task_project_and_name(task_path);
        let rt_compiler = [inc_rt, clean_rt].into_iter().flatten().any(|rt| {
            normalize_gradle_task_path(task_path)
                .and_then(|p| rt.task_dests.get(&p))
                .is_some_and(|td| td.is_compiler)
        });
        let is_compiler = rt_compiler
            || parsed
                .as_ref()
                .is_some_and(|(_, name)| is_direct_compiler_task_name(name));
        let is_lifecycle = parsed
            .as_ref()
            .is_some_and(|(_, name)| is_class_producing_or_lifecycle_task_name(name));
        if !is_compiler && !is_lifecycle {
            continue;
        }

        match (inc_outcomes.get(task_path), clean_outcomes.get(task_path)) {
            (Some(inc_o), Some(clean_o)) => {
                let inc_skipped = matches!(inc_o.as_str(), "NO-SOURCE" | "SKIPPED");
                let clean_skipped = matches!(clean_o.as_str(), "NO-SOURCE" | "SKIPPED");
                if inc_skipped != clean_skipped {
                    fn format_outcome(o: &str) -> &str {
                        if o.is_empty() {
                            "EXECUTED"
                        } else {
                            o
                        }
                    }
                    errors.push(format!(
                        "task '{task_path}' outcome diverged between incremental ({}) and clean ({})",
                        format_outcome(inc_o),
                        format_outcome(clean_o)
                    ));
                }
            }
            (Some(_), None) => {
                errors.push(format!(
                    "task '{task_path}' ran in incremental build but was absent from clean build outcomes"
                ));
            }
            (None, Some(_)) => {
                errors.push(format!(
                    "task '{task_path}' ran in clean build but was absent from incremental build outcomes"
                ));
            }
            (None, None) => unreachable!(),
        }
    }

    errors
}

#[allow(clippy::too_many_arguments)]
fn check_compiler_task_coverage(
    task_spec: &str,
    selected: &BTreeSet<PathBuf>,
    layout: &GradleProjectLayout,
    inc_root: &Path,
    clean_root: &Path,
    clean_discovery_errors: &[(Vec<String>, String)],
    inc_discovery_errors: &[(Vec<String>, String)],
    allow_nonexistent_runtime_dest: bool,
) -> Result<(), String> {
    if let Some(norm_task) = normalize_gradle_task_path(task_spec) {
        if let Some(rt) = layout.task_dests.get(&norm_task) {
            return match &rt.dest {
                RuntimeTaskDestKind::OutsideOrInvalid(_) | RuntimeTaskDestKind::Missing => {
                    Err(norm_task)
                }
                RuntimeTaskDestKind::InsideRoot { rel, canon } => {
                    let matched_dir = selected.iter().find(|d| {
                        *d == rel || canonicalize_best_effort(&clean_root.join(d)) == *canon
                    });
                    if let Some(d) = matched_dir {
                        if dir_has_discovery_error(d, clean_discovery_errors, inc_discovery_errors)
                            || dir_has_discovery_error(
                                rel,
                                clean_discovery_errors,
                                inc_discovery_errors,
                            )
                        {
                            return Err(norm_task);
                        }
                        if dir_contains_class_files(clean_root, d)
                            || dir_contains_class_files(inc_root, d)
                        {
                            Ok(())
                        } else if allow_nonexistent_runtime_dest
                            && !clean_root.join(rel).exists()
                            && !inc_root.join(rel).exists()
                        {
                            Ok(())
                        } else {
                            Err(norm_task)
                        }
                    } else if allow_nonexistent_runtime_dest
                        && !clean_root.join(rel).exists()
                        && !inc_root.join(rel).exists()
                    {
                        Ok(())
                    } else {
                        Err(format!("{norm_task} (output '{}')", to_posix_path(rel)))
                    }
                }
            };
        }
    }

    let has_inspected = selected.iter().any(|d| {
        dir_matches_compiler_task(d, task_spec, layout, inc_root, clean_root)
            && !dir_has_discovery_error(d, clean_discovery_errors, inc_discovery_errors)
            && (dir_contains_class_files(clean_root, d) || dir_contains_class_files(inc_root, d))
    });
    if has_inspected {
        Ok(())
    } else {
        Err(task_spec.trim().to_string())
    }
}

/// Restrict automatic output directory discovery to directories produced by the clean run of
/// the requested tasks, plus incremental-only directories that belong to the requested task graph
/// (e.g., when all sources in a targeted source set were deleted so clean ran `NO-SOURCE`).
///
/// Maps Gradle project paths to actual filesystem `projectDir`s (from runtime `settingsEvaluated`
/// metadata or `settings.gradle[.kts]`) and compiler task output destinations (from runtime
/// `taskGraph.whenReady`), inspecting resolved project directories before generic `src` /
/// `.rewind` pruning. Incremental-only directories that cannot be safely attributed and any
/// executed compiler task or targeted project whose outputs could not be inspected are surfaced so
/// verification returns `Inconclusive` rather than falsely claiming clean.
fn discover_effective_class_dirs_for_tasks(
    inc_root: &Path,
    clean_root: &Path,
    requested_tasks: &[String],
    inc_out: &GradleInvocationOutput,
    clean_out: &GradleInvocationOutput,
    inc_runtime_layout: Option<&GradleProjectLayout>,
    clean_runtime_layout: Option<&GradleProjectLayout>,
) -> EffectiveClassDirs {
    let static_clean_layout;
    let clean_layout: &GradleProjectLayout = match clean_runtime_layout {
        Some(rt) => rt,
        None => {
            let candidate = parse_gradle_settings_layout(clean_root);
            static_clean_layout = if candidate.has_settings_file {
                candidate
            } else {
                parse_gradle_settings_layout(inc_root)
            };
            &static_clean_layout
        }
    };
    let static_inc_layout;
    let inc_layout: &GradleProjectLayout = match inc_runtime_layout {
        Some(rt) => rt,
        None => match clean_runtime_layout {
            Some(rt) => rt,
            None => {
                static_inc_layout = parse_gradle_settings_layout(inc_root);
                if static_inc_layout.has_settings_file {
                    &static_inc_layout
                } else {
                    clean_layout
                }
            }
        },
    };

    let inc_outcomes = parse_gradle_task_outcomes(&inc_out.stdout, &inc_out.stderr);
    let clean_outcomes = parse_gradle_task_outcomes(&clean_out.stdout, &clean_out.stderr);
    let mut layout_divergence_errors =
        reconcile_task_outcomes(&inc_outcomes, &clean_outcomes, inc_runtime_layout, clean_runtime_layout);

    let agreed_compiler_inside_root_dests = match (inc_runtime_layout, clean_runtime_layout) {
        (Some(inc_rt), Some(clean_rt)) => {
            let (errs, agreed) = reconcile_runtime_layouts(inc_rt, clean_rt);
            layout_divergence_errors.extend(errs);
            agreed
        }
        (Some(_), None) => {
            layout_divergence_errors.push(
                "incremental build produced runtime Gradle layout metadata while clean build did not"
                    .to_string(),
            );
            Vec::new()
        }
        (None, None) => {
            if inc_layout.has_settings_file
                && clean_layout.has_settings_file
                && (inc_layout.project_to_dir != clean_layout.project_to_dir
                    || inc_layout.nested_project_to_dir != clean_layout.nested_project_to_dir)
            {
                layout_divergence_errors.push(
                    "incremental and clean settings.gradle project layouts diverged".to_string(),
                );
            }
            Vec::new()
        }
        (None, Some(_)) => Vec::new(),
    };

    let (clean_discovered, clean_discovery_errors) =
        discover_compiled_class_dirs_with_layout(clean_root, Some(clean_layout));
    let clean_dirs: BTreeSet<PathBuf> = clean_discovered.into_iter().collect();
    let mut selected = clean_dirs.clone();
    let mut agreed_dest_proj_map: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    for (task_path, rel) in &agreed_compiler_inside_root_dests {
        if dir_contains_class_files(clean_root, rel) || dir_contains_class_files(inc_root, rel) {
            selected.insert(rel.clone());
            if let Some((Some(tp_slice), _)) = parse_task_project_and_name(task_path) {
                agreed_dest_proj_map.insert(
                    rel.clone(),
                    tp_slice.iter().map(|s| (*s).to_string()).collect(),
                );
            }
        }
    }
    let clean_task_paths: Vec<String> = clean_outcomes.keys().cloned().collect();
    let task_matchers: &[String] = if clean_task_paths.is_empty() {
        requested_tasks
    } else {
        &clean_task_paths
    };

    let has_unmapped_target_project = task_matchers.iter().any(|t| {
        matches!(
            parse_task_project_and_name(t),
            Some((Some(ref tp), _))
                if !resolve_target_project_is_known(tp, clean_layout, inc_root, clean_root, &clean_dirs)
        )
    });

    let (inc_discovered, inc_discovery_errors) =
        discover_compiled_class_dirs_with_layout(inc_root, Some(inc_layout));
    let mut unattributed_inc_dirs = Vec::new();
    for inc_dir in inc_discovered {
        if selected.contains(&inc_dir) {
            continue;
        }
        let Some((dir_parts, lang, source_set)) = parse_gradle_class_dir_components(&inc_dir) else {
            continue;
        };

        let attributed_proj: Option<Vec<String>> = if dir_parts.is_empty() {
            Some(Vec::new())
        } else if let Some(proj) = inc_layout.dir_to_project.get(&dir_parts) {
            Some(proj.clone())
        } else if let Some(nested_proj) = inc_layout.nested_dir_to_project.get(&dir_parts) {
            Some(nested_proj.clone())
        } else if !inc_layout.from_runtime
            && inc_layout.has_settings_file
            && dir_parts.as_slice() == ["buildSrc"]
            && has_gradle_build_script(inc_root, clean_root, &dir_parts)
            && !has_unmapped_target_project
        {
            Some(dir_parts.clone())
        } else if !inc_layout.from_runtime
            && !inc_layout.has_settings_file
            && !has_unmapped_target_project
            && has_gradle_build_script(inc_root, clean_root, &dir_parts)
        {
            Some(dir_parts.clone())
        } else {
            None
        };

        match attributed_proj {
            Some(proj_parts) => {
                if task_matchers.iter().any(|t| {
                    task_matches_gradle_class_dir(t, &proj_parts, &lang, &source_set)
                        || runtime_task_dest_matches_dir(inc_layout, t, &inc_dir, inc_root)
                        || runtime_task_dest_matches_dir(clean_layout, t, &inc_dir, clean_root)
                }) {
                    selected.insert(inc_dir);
                }
            }
            None => {
                if has_unqualified_matcher_for(task_matchers, &lang, &source_set)
                    || task_matchers.iter().any(|t| {
                        runtime_task_dest_matches_dir(inc_layout, t, &inc_dir, inc_root)
                            || runtime_task_dest_matches_dir(clean_layout, t, &inc_dir, clean_root)
                    })
                {
                    selected.insert(inc_dir);
                } else if dir_contains_class_files(inc_root, &inc_dir) {
                    unattributed_inc_dirs.push(inc_dir);
                }
            }
        }
    }

    let mut target_proj_has_inspected_dir = BTreeSet::new();
    for d in &selected {
        if let Some(proj) = agreed_dest_proj_map.get(d) {
            target_proj_has_inspected_dir.insert(proj.clone());
        }
        let Some((dir_parts, _, _)) = parse_gradle_class_dir_components(d) else {
            continue;
        };
        let proj_opt = if dir_parts.is_empty() {
            Some(Vec::new())
        } else if let Some(proj) = clean_layout.dir_to_project.get(&dir_parts) {
            Some(proj.clone())
        } else if let Some(nested_proj) = clean_layout.nested_dir_to_project.get(&dir_parts) {
            Some(nested_proj.clone())
        } else if let Some(proj) = inc_layout.dir_to_project.get(&dir_parts) {
            Some(proj.clone())
        } else if let Some(nested_proj) = inc_layout.nested_dir_to_project.get(&dir_parts) {
            Some(nested_proj.clone())
        } else if has_gradle_build_script(inc_root, clean_root, &dir_parts) {
            Some(dir_parts.clone())
        } else {
            None
        };
        if let Some(proj) = proj_opt {
            target_proj_has_inspected_dir.insert(proj);
        }
    }

    let mut target_compile_no_source_only: BTreeMap<Vec<String>, bool> = BTreeMap::new();
    let mut target_lifecycle_executed: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut uninspectable_tasks_set = BTreeSet::new();
    let mut compiler_projects_checked: BTreeSet<Vec<String>> = BTreeSet::new();

    for (task_path, outcome) in &clean_outcomes {
        let skipped = matches!(outcome.as_str(), "NO-SOURCE" | "SKIPPED");
        let parsed = parse_task_project_and_name(task_path);
        let runtime_is_compiler = normalize_gradle_task_path(task_path)
            .and_then(|p| clean_layout.task_dests.get(&p))
            .is_some_and(|rt| rt.is_compiler);
        let is_compiler = runtime_is_compiler
            || parsed
                .as_ref()
                .is_some_and(|(_, name)| is_direct_compiler_task_name(name));

        if is_compiler {
            if let Some((Some(tp_slice), _)) = &parsed {
                let tp: Vec<String> = tp_slice.iter().map(|s| (*s).to_string()).collect();
                if skipped {
                    target_compile_no_source_only.entry(tp).or_insert(true);
                } else {
                    target_compile_no_source_only.insert(tp.clone(), false);
                    compiler_projects_checked.insert(tp);
                }
            }
            if !skipped {
                if let Err(reason) = check_compiler_task_coverage(
                    task_path,
                    &selected,
                    clean_layout,
                    inc_root,
                    clean_root,
                    &clean_discovery_errors,
                    &inc_discovery_errors,
                    false,
                ) {
                    uninspectable_tasks_set.insert(reason);
                }
            }
        } else if let Some((Some(tp_slice), task_name)) = parsed {
            if is_class_producing_or_lifecycle_task_name(task_name) && !skipped {
                let tp: Vec<String> = tp_slice.iter().map(|s| (*s).to_string()).collect();
                target_lifecycle_executed.insert(tp);
            }
        }
    }

    if clean_outcomes.is_empty() {
        let mut explicitly_requested_qualified_compiler = BTreeSet::new();
        for t in requested_tasks {
            if let Some((Some(_), task_name)) = parse_task_project_and_name(t) {
                if is_direct_compiler_task_name(task_name) {
                    if let Some(norm) = normalize_gradle_task_path(t) {
                        explicitly_requested_qualified_compiler.insert(norm);
                    }
                    if let Err(reason) = check_compiler_task_coverage(
                        t,
                        &selected,
                        clean_layout,
                        inc_root,
                        clean_root,
                        &clean_discovery_errors,
                        &inc_discovery_errors,
                        false,
                    ) {
                        uninspectable_tasks_set.insert(reason);
                    }
                }
            } else if let Some((None, task_name)) = parse_task_project_and_name(t) {
                if is_direct_compiler_task_name(task_name) && clean_layout.task_dests.is_empty() {
                    if let Err(reason) = check_compiler_task_coverage(
                        t,
                        &selected,
                        clean_layout,
                        inc_root,
                        clean_root,
                        &clean_discovery_errors,
                        &inc_discovery_errors,
                        false,
                    ) {
                        uninspectable_tasks_set.insert(reason);
                    }
                }
            }
        }
        for (task_path, rt) in &clean_layout.task_dests {
            if !rt.is_compiler {
                continue;
            }
            let allow_nonexistent = !explicitly_requested_qualified_compiler.contains(task_path);
            if let Err(reason) = check_compiler_task_coverage(
                task_path,
                &selected,
                clean_layout,
                inc_root,
                clean_root,
                &clean_discovery_errors,
                &inc_discovery_errors,
                allow_nonexistent,
            ) {
                uninspectable_tasks_set.insert(reason);
            }
        }
    }

    let mut targeted_projects: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut explicitly_requested_unskipped: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut has_unqualified_compile_task = false;
    for t in requested_tasks.iter().chain(clean_task_paths.iter()) {
        match parse_task_project_and_name(t) {
            Some((Some(tp_slice), task_name)) => {
                if is_class_producing_or_lifecycle_task_name(task_name) {
                    let tp: Vec<String> = tp_slice.iter().map(|s| (*s).to_string()).collect();
                    targeted_projects.insert(tp.clone());
                    if clean_outcomes.is_empty() && !is_direct_compiler_task_name(task_name) {
                        explicitly_requested_unskipped.insert(tp);
                    }
                }
            }
            Some((None, task_name)) if is_class_producing_or_lifecycle_task_name(task_name) => {
                has_unqualified_compile_task = true;
            }
            _ => {}
        }
    }
    if has_unqualified_compile_task {
        for proj in clean_layout.unresolvable_projects.keys() {
            targeted_projects.insert(proj.clone());
        }
        for proj in clean_layout.project_to_dir.keys() {
            if clean_outcomes.is_empty() {
                targeted_projects.insert(proj.clone());
            }
        }
    }

    let mut uninspectable_set = BTreeSet::new();
    let mut discovery_errors_set = BTreeSet::new();
    for tp in &targeted_projects {
        let tp_slices: Vec<&str> = tp.iter().map(String::as_str).collect();
        if clean_layout.unresolvable_projects.contains_key(tp)
            || !resolve_target_project_is_known(&tp_slices, clean_layout, inc_root, clean_root, &clean_dirs)
        {
            uninspectable_set.insert(format_gradle_project_path(tp));
            continue;
        }
        let dir_parts_opt = resolve_dir_parts_for_project(tp, clean_layout, inc_root, clean_root);
        if let Some(ref dir_parts) = dir_parts_opt {
            for (err_parts, msg) in clean_discovery_errors
                .iter()
                .chain(inc_discovery_errors.iter())
            {
                if err_parts.starts_with(dir_parts.as_slice()) {
                    discovery_errors_set.insert(msg.clone());
                    uninspectable_set.insert(format_gradle_project_path(tp));
                }
            }
        }
        let lifecycle_only_unskipped = !compiler_projects_checked.contains(tp)
            && target_lifecycle_executed.contains(tp)
            && !target_compile_no_source_only.get(tp).copied().unwrap_or(false);
        let requested_quiet = !compiler_projects_checked.contains(tp)
            && explicitly_requested_unskipped.contains(tp);

        if (lifecycle_only_unskipped || requested_quiet)
            && !target_proj_has_inspected_dir.contains(tp)
        {
            uninspectable_set.insert(format_gradle_project_path(tp));
        }
    }

    for (err_parts, msg) in clean_discovery_errors
        .iter()
        .chain(inc_discovery_errors.iter())
    {
        if selected.iter().any(|d| {
            path_to_normal_parts(d).is_some_and(|p| p.starts_with(err_parts.as_slice()))
        }) {
            discovery_errors_set.insert(msg.clone());
        }
    }

    EffectiveClassDirs {
        dirs: selected.into_iter().collect(),
        unattributed_inc_dirs,
        uninspectable_target_projects: uninspectable_set.into_iter().collect(),
        uninspectable_compiler_tasks: uninspectable_tasks_set.into_iter().collect(),
        discovery_errors: discovery_errors_set.into_iter().collect(),
        layout_divergence_errors,
    }
}

fn language_hint_for_class_dir(rel_dir: &Path) -> &'static str {
    let comps: Vec<String> = rel_dir
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    for pair in comps.windows(2) {
        if pair[0] == "classes" {
            match pair[1].as_str() {
                "java" => return "java",
                "kotlin" => return "kotlin",
                "scala" => return "scala",
                _ => {}
            }
        }
    }
    "jvm"
}

fn infer_class_name_from_rel(rel_inside_dir: &Path) -> String {
    let s = to_posix_path(rel_inside_dir);
    s.strip_suffix(".class").unwrap_or(&s).to_string()
}

fn join_rel_class_path(rel_dir: &Path, rel_inside: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in rel_dir.components().chain(rel_inside.components()) {
        if let Component::Normal(os) = comp {
            out.push(os);
        }
    }
    out
}

fn is_blocked_rel_path(rel_class_path: &Path, blocked_paths: &BTreeSet<PathBuf>) -> bool {
    blocked_paths
        .iter()
        .any(|blocked| blocked.as_os_str().is_empty() || rel_class_path.starts_with(blocked))
}

enum ClassDirLookup {
    Missing,
    Invalid,
    Ready {
        canon_dir: PathBuf,
        active_dirs: BTreeSet<PathBuf>,
    },
}

fn resolve_class_dir_root(
    root: &Path,
    canon_root: &Path,
    rel_dir: &Path,
    rel_dir_key: &Path,
    scan_errors: &mut Vec<String>,
    blocked_paths: &mut BTreeSet<PathBuf>,
) -> ClassDirLookup {
    let mut cur = root.to_path_buf();
    let mut canon_cur = canon_root.to_path_buf();
    let mut active_dirs = BTreeSet::new();
    active_dirs.insert(canon_root.to_path_buf());

    for comp in rel_dir.components() {
        let Component::Normal(part) = comp else {
            continue;
        };
        let parent_canon = canon_cur.clone();
        cur.push(part);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return ClassDirLookup::Missing;
            }
            Err(err) => {
                scan_errors.push(format!("failed to inspect '{}': {err}", cur.display()));
                blocked_paths.insert(rel_dir_key.to_path_buf());
                return ClassDirLookup::Invalid;
            }
        };

        if meta.file_type().is_symlink() {
            let target = match fs::canonicalize(&cur) {
                Ok(target) => target,
                Err(err) => {
                    scan_errors.push(format!(
                        "failed to resolve symlink '{}': {err}",
                        cur.display()
                    ));
                    blocked_paths.insert(rel_dir_key.to_path_buf());
                    return ClassDirLookup::Invalid;
                }
            };
            if !target.starts_with(canon_root) {
                scan_errors.push(format!(
                    "symlink '{}' resolves to '{}' outside build root '{}'",
                    cur.display(),
                    target.display(),
                    root.display()
                ));
                blocked_paths.insert(rel_dir_key.to_path_buf());
                return ClassDirLookup::Invalid;
            }
            let target_meta = match fs::metadata(&target) {
                Ok(meta) => meta,
                Err(err) => {
                    scan_errors.push(format!(
                        "failed to inspect symlink target '{}': {err}",
                        cur.display()
                    ));
                    blocked_paths.insert(rel_dir_key.to_path_buf());
                    return ClassDirLookup::Invalid;
                }
            };
            if !target_meta.is_dir() {
                scan_errors.push(format!("class dir '{}' is not a directory", cur.display()));
                blocked_paths.insert(rel_dir_key.to_path_buf());
                return ClassDirLookup::Invalid;
            }
            if active_dirs.contains(&target) || parent_canon.starts_with(&target) {
                scan_errors.push(format!(
                    "symlink cycle detected at '{}' -> '{}'",
                    cur.display(),
                    target.display()
                ));
                blocked_paths.insert(rel_dir_key.to_path_buf());
                return ClassDirLookup::Invalid;
            }
            active_dirs.insert(target.clone());
            canon_cur = target;
        } else if meta.is_dir() {
            let target = match fs::canonicalize(&cur) {
                Ok(target) => target,
                Err(err) => {
                    scan_errors.push(format!(
                        "failed to canonicalize directory '{}': {err}",
                        cur.display()
                    ));
                    blocked_paths.insert(rel_dir_key.to_path_buf());
                    return ClassDirLookup::Invalid;
                }
            };
            if !target.starts_with(canon_root) {
                scan_errors.push(format!(
                    "directory '{}' resolves to '{}' outside build root '{}'",
                    cur.display(),
                    target.display(),
                    root.display()
                ));
                blocked_paths.insert(rel_dir_key.to_path_buf());
                return ClassDirLookup::Invalid;
            }
            active_dirs.insert(target.clone());
            canon_cur = target;
        } else {
            scan_errors.push(format!("class dir '{}' is not a directory", cur.display()));
            blocked_paths.insert(rel_dir_key.to_path_buf());
            return ClassDirLookup::Invalid;
        }
    }

    ClassDirLookup::Ready {
        canon_dir: canon_cur,
        active_dirs,
    }
}

struct ClassDirWalkCtx<'a> {
    root_display: &'a Path,
    canon_root: &'a Path,
    rel_dir_key: &'a Path,
    lang_hint: &'a str,
    active_dirs: BTreeSet<PathBuf>,
    out: &'a mut BTreeMap<PathBuf, (String, PathBuf, String)>,
    scan_errors: &'a mut Vec<String>,
    blocked_paths: &'a mut BTreeSet<PathBuf>,
}

fn walk_class_dir(
    ctx: &mut ClassDirWalkCtx<'_>,
    logical_dir: &Path,
    canon_dir: &Path,
    rel_inside: &Path,
) {
    let read_dir = match fs::read_dir(canon_dir) {
        Ok(rd) => rd,
        Err(err) => {
            ctx.scan_errors
                .push(format!("failed to walk '{}': {err}", logical_dir.display()));
            ctx.blocked_paths
                .insert(join_rel_class_path(ctx.rel_dir_key, rel_inside));
            return;
        }
    };
    let mut entries = Vec::new();
    for item in read_dir {
        match item {
            Ok(entry) => entries.push(entry),
            Err(err) => {
                ctx.scan_errors
                    .push(format!("failed to walk '{}': {err}", logical_dir.display()));
                ctx.blocked_paths
                    .insert(join_rel_class_path(ctx.rel_dir_key, rel_inside));
            }
        }
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let file_name = entry.file_name();
        if ctx.rel_dir_key.as_os_str().is_empty() && rel_inside.as_os_str().is_empty() {
            if let Some(name) = file_name.to_str() {
                if matches!(name, ".git" | ".gradle") || is_rewind_internal_dir_name(name) {
                    continue;
                }
            }
        }

        let child_logical = logical_dir.join(&file_name);
        let child_rel = rel_inside.join(&file_name);
        let full_rel = join_rel_class_path(ctx.rel_dir_key, &child_rel);
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                ctx.scan_errors.push(format!(
                    "failed to inspect '{}': {err}",
                    child_logical.display()
                ));
                ctx.blocked_paths.insert(full_rel);
                continue;
            }
        };

        if file_type.is_dir() {
            let child_canon = match fs::canonicalize(entry.path()) {
                Ok(c) => c,
                Err(err) => {
                    ctx.scan_errors.push(format!(
                        "failed to walk '{}': {err}",
                        child_logical.display()
                    ));
                    ctx.blocked_paths.insert(full_rel);
                    continue;
                }
            };
            if !child_canon.starts_with(ctx.canon_root) {
                ctx.scan_errors.push(format!(
                    "directory '{}' resolves to '{}' outside build root '{}'",
                    child_logical.display(),
                    child_canon.display(),
                    ctx.root_display.display()
                ));
                ctx.blocked_paths.insert(full_rel);
                continue;
            }
            if ctx.active_dirs.contains(&child_canon) {
                ctx.scan_errors.push(format!(
                    "directory cycle detected at '{}' -> '{}'",
                    child_logical.display(),
                    child_canon.display()
                ));
                ctx.blocked_paths.insert(full_rel);
                continue;
            }
            ctx.active_dirs.insert(child_canon.clone());
            walk_class_dir(ctx, &child_logical, &child_canon, &child_rel);
            ctx.active_dirs.remove(&child_canon);
        } else if file_type.is_file() {
            if Path::new(&file_name).extension() == Some(std::ffi::OsStr::new("class")) {
                let inferred_name = infer_class_name_from_rel(&child_rel);
                ctx.out
                    .insert(full_rel, (ctx.lang_hint.to_string(), entry.path(), inferred_name));
            }
        } else if file_type.is_symlink() {
            let canon_target = match fs::canonicalize(entry.path()) {
                Ok(t) => t,
                Err(err) => {
                    ctx.scan_errors.push(format!(
                        "failed to resolve symlink '{}': {err}",
                        child_logical.display()
                    ));
                    ctx.blocked_paths.insert(full_rel);
                    continue;
                }
            };
            if !canon_target.starts_with(ctx.canon_root) {
                ctx.scan_errors.push(format!(
                    "symlink '{}' resolves to '{}' outside build root '{}'",
                    child_logical.display(),
                    canon_target.display(),
                    ctx.root_display.display()
                ));
                ctx.blocked_paths.insert(full_rel);
                continue;
            }
            let target_meta = match fs::metadata(&canon_target) {
                Ok(m) => m,
                Err(err) => {
                    ctx.scan_errors.push(format!(
                        "failed to inspect symlink target '{}': {err}",
                        child_logical.display()
                    ));
                    ctx.blocked_paths.insert(full_rel);
                    continue;
                }
            };
            if target_meta.is_dir() {
                if ctx.active_dirs.contains(&canon_target) || canon_dir.starts_with(&canon_target) {
                    ctx.scan_errors.push(format!(
                        "symlink cycle detected at '{}' -> '{}'",
                        child_logical.display(),
                        canon_target.display()
                    ));
                    ctx.blocked_paths.insert(full_rel);
                    continue;
                }
                ctx.active_dirs.insert(canon_target.clone());
                walk_class_dir(ctx, &child_logical, &canon_target, &child_rel);
                ctx.active_dirs.remove(&canon_target);
            } else if target_meta.is_file() {
                if Path::new(&file_name).extension() == Some(std::ffi::OsStr::new("class")) {
                    let inferred_name = infer_class_name_from_rel(&child_rel);
                    ctx.out.insert(
                        full_rel,
                        (ctx.lang_hint.to_string(), canon_target, inferred_name),
                    );
                }
            } else {
                ctx.scan_errors.push(format!(
                    "unsupported symlink target type for '{}'",
                    child_logical.display()
                ));
                ctx.blocked_paths.insert(full_rel);
            }
        } else if Path::new(&file_name).extension() == Some(std::ffi::OsStr::new("class")) {
            ctx.scan_errors.push(format!(
                "unsupported non-regular file type for '{}'",
                child_logical.display()
            ));
            ctx.blocked_paths.insert(full_rel);
        }
    }
}

/// Collects `.class` files under `root/rel_dir`, following symlinked `.class` files and package
/// directories contained within `root` with cycle detection. Returns `false` when the directory
/// does not exist; escaping, dangling, cyclic, or unreadable entries are appended to `scan_errors`.
fn collect_class_files_with_blocked(
    root: &Path,
    rel_dir: &Path,
    out: &mut BTreeMap<PathBuf, (String, PathBuf, String)>,
    scan_errors: &mut Vec<String>,
    blocked_paths: &mut BTreeSet<PathBuf>,
) -> bool {
    let rel_dir_key = join_rel_class_path(rel_dir, Path::new(""));
    let canon_root = match fs::canonicalize(root) {
        Ok(c) => c,
        Err(err) => {
            scan_errors.push(format!(
                "failed to canonicalize build root '{}': {err}",
                root.display()
            ));
            blocked_paths.insert(rel_dir_key);
            return true;
        }
    };

    let (canon_dir, active_dirs) = match resolve_class_dir_root(
        root,
        &canon_root,
        rel_dir,
        &rel_dir_key,
        scan_errors,
        blocked_paths,
    ) {
        ClassDirLookup::Missing => return false,
        ClassDirLookup::Invalid => return true,
        ClassDirLookup::Ready {
            canon_dir,
            active_dirs,
        } => (canon_dir, active_dirs),
    };

    let dir = root.join(rel_dir);
    let lang_hint = language_hint_for_class_dir(rel_dir).to_string();
    let mut ctx = ClassDirWalkCtx {
        root_display: root,
        canon_root: &canon_root,
        rel_dir_key: &rel_dir_key,
        lang_hint: &lang_hint,
        active_dirs,
        out,
        scan_errors,
        blocked_paths,
    };
    walk_class_dir(&mut ctx, &dir, &canon_dir, Path::new(""));
    true
}

/// Lexically normalizes a project-relative class dir. Rejects absolute paths and `..` escapes so a
/// class dir can only ever be resolved against (and differ between) the two build roots.
fn normalize_relative_class_dir(rel: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(os) => out.push(os),
            Component::ParentDir => {
                if !out.pop() {
                    bail!(
                        "class dir '{}' escapes the project directory",
                        rel.display()
                    );
                }
            }
            Component::RootDir | Component::Prefix(_) => bail!(
                "class dir '{}' must be relative to the project directory",
                rel.display()
            ),
        }
    }
    Ok(out)
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Converts a user-supplied `--class-dir` into a normalized project-relative path. An absolute path
/// inside the project is relativized (so it is resolved against both the incremental and the clean
/// root); an absolute path outside the project, or a relative path escaping it, is an error.
pub fn relativize_class_dir(project_dir: &Path, class_dir: &Path) -> Result<PathBuf> {
    if !class_dir.is_absolute() {
        return normalize_relative_class_dir(class_dir);
    }
    let mut project_candidates = vec![lexical_absolute(project_dir)];
    if let Ok(canon) = fs::canonicalize(project_dir) {
        project_candidates.push(canon);
    }
    let mut dir_candidates = vec![lexical_absolute(class_dir)];
    if let Ok(canon) = fs::canonicalize(class_dir) {
        dir_candidates.push(canon);
    }
    for dir in &dir_candidates {
        for project in &project_candidates {
            if let Ok(rel) = dir.strip_prefix(project) {
                return normalize_relative_class_dir(rel);
            }
        }
    }
    bail!(
        "class dir '{}' is outside the project directory '{}'; pass a path inside the project (absolute or project-relative)",
        class_dir.display(),
        project_dir.display()
    )
}

struct ClassPairWorkItem {
    rel_class_path: String,
    language_hint: String,
    inferred_class_name: String,
    inc_path: Option<PathBuf>,
    clean_path: Option<PathBuf>,
}

enum PairOutcome {
    ExactRawMatch,
    CpReorderedIdentical,
    Discrepancy(IcDiscrepancy),
}

fn evaluate_class_pair(item: &ClassPairWorkItem) -> PairOutcome {
    match (&item.inc_path, &item.clean_path) {
        (None, Some(clean_path)) => {
            let clean_fp = fs::read(clean_path)
                .ok()
                .and_then(|b| fingerprint_class_bytes(&b).ok());
            let class_name = clean_fp
                .as_ref()
                .map(|fp| fp.class_name.clone())
                .unwrap_or_else(|| item.inferred_class_name.clone());
            let language_hint = if item.language_hint == "jvm"
                && clean_fp.as_ref().is_some_and(|fp| fp.has_kotlin_metadata)
            {
                "kotlin".to_string()
            } else {
                item.language_hint.clone()
            };
            PairOutcome::Discrepancy(IcDiscrepancy {
                relative_class_path: item.rel_class_path.clone(),
                class_name,
                language_hint,
                kind: IcDiscrepancyKind::MissingInIncremental,
                details: vec![format!(
                    "class '{}' produced in clean build is missing in incremental output",
                    item.rel_class_path
                )],
                incremental_abi_sha256: None,
                clean_abi_sha256: clean_fp.as_ref().map(|fp| fp.abi_sha256.clone()),
                incremental_bytecode_sha256: None,
                clean_bytecode_sha256: clean_fp.as_ref().map(|fp| fp.bytecode_sha256.clone()),
                remediation: remediation_for_kind(IcDiscrepancyKind::MissingInIncremental),
            })
        }
        (Some(inc_path), None) => {
            let inc_fp = fs::read(inc_path)
                .ok()
                .and_then(|b| fingerprint_class_bytes(&b).ok());
            let class_name = inc_fp
                .as_ref()
                .map(|fp| fp.class_name.clone())
                .unwrap_or_else(|| item.inferred_class_name.clone());
            let language_hint = if item.language_hint == "jvm"
                && inc_fp.as_ref().is_some_and(|fp| fp.has_kotlin_metadata)
            {
                "kotlin".to_string()
            } else {
                item.language_hint.clone()
            };
            PairOutcome::Discrepancy(IcDiscrepancy {
                relative_class_path: item.rel_class_path.clone(),
                class_name,
                language_hint,
                kind: IcDiscrepancyKind::StaleExtraInIncremental,
                details: vec![format!(
                    "orphan class '{}' present in incremental output does not exist in clean build",
                    item.rel_class_path
                )],
                incremental_abi_sha256: inc_fp.as_ref().map(|fp| fp.abi_sha256.clone()),
                clean_abi_sha256: None,
                incremental_bytecode_sha256: inc_fp.as_ref().map(|fp| fp.bytecode_sha256.clone()),
                clean_bytecode_sha256: None,
                remediation: remediation_for_kind(IcDiscrepancyKind::StaleExtraInIncremental),
            })
        }
        (Some(inc_path), Some(clean_path)) => {
            let inc_bytes = match fs::read(inc_path) {
                Ok(b) => b,
                Err(err) => {
                    return PairOutcome::Discrepancy(IcDiscrepancy {
                        relative_class_path: item.rel_class_path.clone(),
                        class_name: item.inferred_class_name.clone(),
                        language_hint: item.language_hint.clone(),
                        kind: IcDiscrepancyKind::ClassParseError,
                        details: vec![format!(
                            "failed to read incremental class '{}': {err}",
                            inc_path.display()
                        )],
                        incremental_abi_sha256: None,
                        clean_abi_sha256: None,
                        incremental_bytecode_sha256: None,
                        clean_bytecode_sha256: None,
                        remediation: remediation_for_kind(IcDiscrepancyKind::ClassParseError),
                    });
                }
            };
            let clean_bytes = match fs::read(clean_path) {
                Ok(b) => b,
                Err(err) => {
                    return PairOutcome::Discrepancy(IcDiscrepancy {
                        relative_class_path: item.rel_class_path.clone(),
                        class_name: item.inferred_class_name.clone(),
                        language_hint: item.language_hint.clone(),
                        kind: IcDiscrepancyKind::ClassParseError,
                        details: vec![format!(
                            "failed to read clean class '{}': {err}",
                            clean_path.display()
                        )],
                        incremental_abi_sha256: None,
                        clean_abi_sha256: None,
                        incremental_bytecode_sha256: None,
                        clean_bytecode_sha256: None,
                        remediation: remediation_for_kind(IcDiscrepancyKind::ClassParseError),
                    });
                }
            };

            let inc_fp = match fingerprint_class_bytes(&inc_bytes) {
                Ok(fp) => fp,
                Err(err) => {
                    return PairOutcome::Discrepancy(IcDiscrepancy {
                        relative_class_path: item.rel_class_path.clone(),
                        class_name: item.inferred_class_name.clone(),
                        language_hint: item.language_hint.clone(),
                        kind: IcDiscrepancyKind::ClassParseError,
                        details: vec![format!(
                            "failed to parse incremental class '{}': {err}",
                            item.rel_class_path
                        )],
                        incremental_abi_sha256: None,
                        clean_abi_sha256: None,
                        incremental_bytecode_sha256: None,
                        clean_bytecode_sha256: None,
                        remediation: remediation_for_kind(IcDiscrepancyKind::ClassParseError),
                    });
                }
            };
            let clean_fp = match fingerprint_class_bytes(&clean_bytes) {
                Ok(fp) => fp,
                Err(err) => {
                    return PairOutcome::Discrepancy(IcDiscrepancy {
                        relative_class_path: item.rel_class_path.clone(),
                        class_name: inc_fp.class_name.clone(),
                        language_hint: item.language_hint.clone(),
                        kind: IcDiscrepancyKind::ClassParseError,
                        details: vec![format!(
                            "failed to parse clean class '{}': {err}",
                            item.rel_class_path
                        )],
                        incremental_abi_sha256: Some(inc_fp.abi_sha256),
                        clean_abi_sha256: None,
                        incremental_bytecode_sha256: Some(inc_fp.bytecode_sha256),
                        clean_bytecode_sha256: None,
                        remediation: remediation_for_kind(IcDiscrepancyKind::ClassParseError),
                    });
                }
            };

            let language_hint = if item.language_hint == "jvm"
                && (inc_fp.has_kotlin_metadata || clean_fp.has_kotlin_metadata)
            {
                "kotlin".to_string()
            } else {
                item.language_hint.clone()
            };

            match compare_class_fingerprints(
                &item.rel_class_path,
                &language_hint,
                &inc_fp,
                &clean_fp,
            ) {
                Some(discrepancy) => PairOutcome::Discrepancy(discrepancy),
                None => {
                    if inc_fp.raw_sha256 == clean_fp.raw_sha256 {
                        PairOutcome::ExactRawMatch
                    } else {
                        PairOutcome::CpReorderedIdentical
                    }
                }
            }
        }
        (None, None) => unreachable!("class work item always has at least one path"),
    }
}

/// Compare compiled `.class` trees between an incremental workspace and a clean workspace.
pub fn compare_compiled_trees(
    incremental_root: &Path,
    clean_root: &Path,
    class_dirs: &[PathBuf],
    max_findings: usize,
) -> Result<IcComparisonSummary> {
    let explicit_dirs = !class_dirs.is_empty();
    compare_compiled_trees_impl(
        incremental_root,
        clean_root,
        class_dirs,
        explicit_dirs,
        max_findings,
    )
}

fn compare_compiled_trees_impl(
    incremental_root: &Path,
    clean_root: &Path,
    class_dirs: &[PathBuf],
    strict_missing_dirs: bool,
    max_findings: usize,
) -> Result<IcComparisonSummary> {
    if !incremental_root.is_dir() {
        bail!(
            "incremental_root '{}' is not a directory",
            incremental_root.display()
        );
    }
    if !clean_root.is_dir() {
        bail!("clean_root '{}' is not a directory", clean_root.display());
    }
    if let (Ok(a), Ok(b)) = (fs::canonicalize(incremental_root), fs::canonicalize(clean_root)) {
        if a == b {
            bail!(
                "incremental_root and clean_root resolve to the same directory '{}'; refusing to compare a build output with itself",
                a.display()
            );
        }
    }
    let class_dirs: Vec<PathBuf> = class_dirs
        .iter()
        .map(|d| normalize_relative_class_dir(d))
        .collect::<Result<_>>()?;

    let dirs_to_scan: Vec<PathBuf> = if class_dirs.is_empty() {
        let mut union = BTreeSet::new();
        for d in discover_compiled_class_dirs(incremental_root) {
            union.insert(d);
        }
        for d in discover_compiled_class_dirs(clean_root) {
            union.insert(d);
        }
        union.into_iter().collect()
    } else {
        let mut unique = BTreeSet::new();
        for d in &class_dirs {
            unique.insert(d.clone());
        }
        unique.into_iter().collect()
    };

    let mut inc_files = BTreeMap::new();
    let mut clean_files = BTreeMap::new();
    let mut scan_errors = Vec::new();
    let mut blocked_paths = BTreeSet::new();
    for rel_dir in &dirs_to_scan {
        let inc_dir = incremental_root.join(rel_dir);
        let clean_dir = clean_root.join(rel_dir);
        if let (Ok(a), Ok(b)) = (fs::canonicalize(&inc_dir), fs::canonicalize(&clean_dir)) {
            if a == b {
                bail!(
                    "class dir '{}' resolves to the same directory '{}' in the incremental and the clean build; refusing to compare a build output with itself",
                    to_posix_path(rel_dir),
                    a.display()
                );
            }
        }
        let inc_present = collect_class_files_with_blocked(
            incremental_root,
            rel_dir,
            &mut inc_files,
            &mut scan_errors,
            &mut blocked_paths,
        );
        let clean_present = collect_class_files_with_blocked(
            clean_root,
            rel_dir,
            &mut clean_files,
            &mut scan_errors,
            &mut blocked_paths,
        );
        if strict_missing_dirs {
            if !inc_present {
                scan_errors.push(format!(
                    "class dir '{}' does not exist in the incremental build output",
                    to_posix_path(rel_dir)
                ));
            }
            if !clean_present {
                scan_errors.push(format!(
                    "class dir '{}' does not exist in the clean build output",
                    to_posix_path(rel_dir)
                ));
            }
        }
    }

    let mut all_keys: BTreeSet<PathBuf> = BTreeSet::new();
    for k in inc_files.keys() {
        all_keys.insert(k.clone());
    }
    for k in clean_files.keys() {
        all_keys.insert(k.clone());
    }

    let work_items: Vec<ClassPairWorkItem> = all_keys
        .into_iter()
        .filter_map(|rel_class_key| {
            let inc_entry = inc_files.get(&rel_class_key);
            let clean_entry = clean_files.get(&rel_class_key);
            if (inc_entry.is_none() || clean_entry.is_none())
                && is_blocked_rel_path(&rel_class_key, &blocked_paths)
            {
                return None;
            }
            let (language_hint, inferred_class_name) = match (inc_entry, clean_entry) {
                (_, Some((lang, _, name))) => (lang.clone(), name.clone()),
                (Some((lang, _, name)), None) => (lang.clone(), name.clone()),
                (None, None) => unreachable!(),
            };
            Some(ClassPairWorkItem {
                rel_class_path: to_posix_path(&rel_class_key),
                language_hint,
                inferred_class_name,
                inc_path: inc_entry.map(|(_, p, _)| p.clone()),
                clean_path: clean_entry.map(|(_, p, _)| p.clone()),
            })
        })
        .collect();

    let outcomes: Vec<PairOutcome> = work_items.par_iter().map(evaluate_class_pair).collect();

    let mut summary = IcComparisonSummary {
        classes_compared: outcomes.len(),
        scan_errors,
        ..Default::default()
    };
    for outcome in outcomes {
        match outcome {
            PairOutcome::ExactRawMatch => summary.exact_raw_matches += 1,
            PairOutcome::CpReorderedIdentical => summary.cp_reordered_identical_count += 1,
            PairOutcome::Discrepancy(discrepancy) => {
                // Count every discrepancy; `max_findings` only limits what is listed.
                summary.total_findings += 1;
                if discrepancy.kind == IcDiscrepancyKind::ClassParseError {
                    summary.class_parse_errors += 1;
                }
                if summary.findings.len() < max_findings {
                    summary.findings.push(discrepancy);
                } else {
                    summary.truncated = true;
                }
            }
        }
    }

    Ok(summary)
}

// ---------------------------------------------------------------------------
// 2-Run Incremental vs. Clean Compilation Driver
// ---------------------------------------------------------------------------

fn clear_explicit_class_dirs_in_clean_guard(
    clean_root: &Path,
    explicit_class_dirs: &[PathBuf],
) -> Result<()> {
    if explicit_class_dirs.is_empty() {
        return Ok(());
    }
    let canon_root = fs::canonicalize(clean_root).with_context(|| {
        format!(
            "failed to canonicalize clean build directory '{}'",
            clean_root.display()
        )
    })?;
    for rel_dir in explicit_class_dirs {
        let rel = normalize_relative_class_dir(rel_dir)?;
        if rel.as_os_str().is_empty() {
            // Never remove `clean_root` itself when `--class-dir .` is given; only prune `.class`
            // files outside VCS/Gradle metadata so stale root-level classes cannot taint clean run.
            let walker = WalkDir::new(&canon_root).follow_links(false).into_iter().filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                !(e.file_type().is_dir()
                    && (matches!(name.as_ref(), ".git" | ".gradle")
                        || is_rewind_internal_dir_name(name.as_ref())))
            });
            for entry in walker.flatten() {
                if entry.file_type().is_file()
                    && entry.path().extension().is_some_and(|ext| ext == "class")
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
            continue;
        }
        let cand = clean_root.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if let Some(parent) = cand.parent() {
                if let Ok(canon_parent) = fs::canonicalize(parent) {
                    if canon_parent.starts_with(&canon_root) {
                        fs::remove_file(&cand).with_context(|| {
                            format!("failed to remove symlinked class dir '{}'", cand.display())
                        })?;
                    }
                }
            }
        } else if meta.is_dir() {
            let canon_cand = fs::canonicalize(&cand).with_context(|| {
                format!("failed to canonicalize clean class dir '{}'", cand.display())
            })?;
            if canon_cand.starts_with(&canon_root) && canon_cand != canon_root {
                fs::remove_dir_all(&canon_cand).with_context(|| {
                    format!(
                        "failed to clear clean class dir '{}'",
                        canon_cand.display()
                    )
                })?;
            }
        } else if meta.is_file() {
            if let Some(parent) = cand.parent() {
                if let Ok(canon_parent) = fs::canonicalize(parent) {
                    if canon_parent.starts_with(&canon_root) {
                        fs::remove_file(&cand).with_context(|| {
                            format!("failed to remove clean class file '{}'", cand.display())
                        })?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Verify incremental compilation outputs against a clean `--rerun-tasks --no-build-cache` build
/// using the real `gradlew` binary in `cfg.project_dir`.
pub fn verify_incremental_compilation(cfg: &VerifyIcConfig) -> Result<VerifyIcReport> {
    verify_incremental_compilation_with(cfg, run_gradlew_command)
}

fn build_ic_gradle_args(
    tasks: &[String],
    gradle_args: &[String],
    extra_flags: &[&str],
) -> Vec<String> {
    let clean_tasks = strip_project_dir_override_args(tasks);
    let clean_gradle_args = strip_project_dir_override_args(gradle_args);
    let mut args = clean_tasks;
    for flag in extra_flags {
        args.push((*flag).to_string());
    }
    if !clean_gradle_args
        .iter()
        .any(|a| a == "--daemon" || a == "--no-daemon")
    {
        args.push("--no-daemon".to_string());
    }
    if !clean_gradle_args
        .iter()
        .any(|a| a == "--console" || a.starts_with("--console="))
    {
        args.push("--console=plain".to_string());
    }
    args.extend(clean_gradle_args);
    args
}

fn prepare_ic_runtime_meta(
    prefix: &str,
) -> Result<(TempDirGuard, (PathBuf, PathBuf, PathBuf), String)> {
    let meta = TempDirGuard::new(prefix)?;
    let root_map = meta.path().join("gradle-project-dirs.txt");
    let nested_map = meta.path().join("gradle-nested-project-dirs.txt");
    let task_dests_map = meta.path().join("gradle-task-dests.txt");
    let init_script = meta.path().join("rewind-ic-project-dirs.init.gradle");
    fs::write(
        &init_script,
        build_ic_project_dirs_init_script(&root_map, &nested_map, &task_dests_map),
    )?;
    let init_str = init_script.to_string_lossy().into_owned();
    Ok((meta, (root_map, nested_map, task_dests_map), init_str))
}

/// Verify incremental compilation outputs against a clean `--rerun-tasks --no-build-cache` build
/// using a custom/mock Gradle runner.
pub fn verify_incremental_compilation_with<F>(
    cfg: &VerifyIcConfig,
    mut runner: F,
) -> Result<VerifyIcReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    if cfg.tasks.is_empty() {
        bail!("at least one Gradle task must be specified");
    }
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }
    // Resolve explicit class dirs to project-relative paths before any build runs, so that each
    // one is joined onto both the incremental and the clean root (an absolute path would otherwise
    // make both sides point at the incremental output).
    let explicit_class_dirs: Vec<PathBuf> = cfg
        .class_dirs
        .iter()
        .map(|d| relativize_class_dir(&cfg.project_dir, d))
        .collect::<Result<_>>()?;

    if let Some(flag) = find_project_dir_override_flag(&cfg.tasks, &cfg.gradle_args) {
        let reason = format!(
            "Gradle flag '{flag}' overrides the project directory and would escape the isolated verification workspace"
        );
        return Ok(VerifyIcReport {
            clean_matches_incremental: false,
            verdict: IcVerdict::Inconclusive,
            verdict_reason: reason.clone(),
            total_findings: 0,
            scan_errors: Vec::new(),
            incremental_exit_code: -1,
            clean_exit_code: -1,
            class_dirs_inspected: explicit_class_dirs
                .iter()
                .map(|p| to_posix_path(p))
                .collect(),
            classes_compared: 0,
            exact_raw_matches: 0,
            cp_reordered_identical_count: 0,
            findings: Vec::new(),
            truncated: false,
            remediations: vec![
                "Remove `-p` / `--project-dir` overrides from `--gradle-arg` or tasks and pass the target project root via `--dir` instead."
                    .to_string(),
            ],
            summary: format!("Inconclusive: {reason}."),
        });
    }

    if let Some(flag) = cfg
        .gradle_args
        .iter()
        .chain(cfg.tasks.iter())
        .find(|a| matches!(a.as_str(), "--rerun-tasks" | "--dry-run" | "-m"))
    {
        let reason = format!(
            "Gradle flag '{}' defeats incremental compilation verification (--rerun-tasks forces a clean rebuild; --dry-run/-m skips task actions)",
            flag
        );
        return Ok(VerifyIcReport {
            clean_matches_incremental: false,
            verdict: IcVerdict::Inconclusive,
            verdict_reason: reason.clone(),
            total_findings: 0,
            scan_errors: Vec::new(),
            incremental_exit_code: -1,
            clean_exit_code: -1,
            class_dirs_inspected: explicit_class_dirs
                .iter()
                .map(|p| to_posix_path(p))
                .collect(),
            classes_compared: 0,
            exact_raw_matches: 0,
            cp_reordered_identical_count: 0,
            findings: Vec::new(),
            truncated: false,
            remediations: vec![
                "Remove `--rerun-tasks`, `--dry-run`, and `-m` from `--gradle-arg` and re-run `rewind build verify ic`."
                    .to_string(),
            ],
            summary: format!("Inconclusive: {reason}."),
        });
    }

    let explicit_mode = !explicit_class_dirs.is_empty();

    // Run 1 (Incremental): copy project into an isolated TempDirGuard preserving build/ & .gradle/
    // incremental state so cfg.project_dir is never mutated.
    let inc_guard = TempDirGuard::new("verify-ic-inc")?;
    copy_project_preserving_incremental_state(&cfg.project_dir, inc_guard.path())?;
    let _inc_meta_guard: Option<TempDirGuard>;
    let inc_runtime_layout_paths: Option<(PathBuf, PathBuf, PathBuf)>;
    let inc_args = if !explicit_mode {
        let (meta, paths, init_str) = prepare_ic_runtime_meta("verify-ic-inc-meta")?;
        _inc_meta_guard = Some(meta);
        inc_runtime_layout_paths = Some(paths);
        build_ic_gradle_args(&cfg.tasks, &cfg.gradle_args, &["--init-script", &init_str])
    } else {
        _inc_meta_guard = None;
        inc_runtime_layout_paths = None;
        build_ic_gradle_args(&cfg.tasks, &cfg.gradle_args, &[])
    };
    let inc_out = runner(&GradleInvocation {
        work_dir: inc_guard.path().to_path_buf(),
        args: inc_args,
    })
    .context("incremental Gradle build invocation failed")?;

    let inc_runtime_layout = if !explicit_mode {
        inc_runtime_layout_paths.as_ref().and_then(
            |(root_map, nested_map, task_dests_map)| {
                parse_runtime_project_dirs_files(
                    inc_guard.path(),
                    root_map,
                    nested_map,
                    task_dests_map,
                )
            },
        )
    } else {
        None
    };

    // Run 2 (Clean): copy project into an isolated TempDirGuard and run with --rerun-tasks --no-build-cache.
    let clean_guard = TempDirGuard::new("verify-ic-clean")?;
    let mut clean_skip_dirs = explicit_class_dirs.clone();
    if !explicit_mode {
        // Also exclude `<projectDir>/build` for subprojects declared in `settings.gradle[.kts]`
        // even if they rely on root `subprojects { ... }` without a local `build.gradle[.kts]`,
        // plus any runtime-discovered project `build/` directories and validated in-project
        // custom compiler destinations from the incremental run (e.g. `out/generated-classes`).
        let pre_layout = parse_gradle_settings_layout(&cfg.project_dir);
        for dir_parts in pre_layout
            .project_to_dir
            .values()
            .chain(pre_layout.nested_project_to_dir.values())
        {
            let build_dir = join_rel_parts(Path::new(""), dir_parts).join("build");
            if !clean_skip_dirs.contains(&build_dir) {
                clean_skip_dirs.push(build_dir);
            }
        }
        if let Some(inc_rt) = inc_runtime_layout.as_ref() {
            for dir_parts in inc_rt
                .project_to_dir
                .values()
                .chain(inc_rt.nested_project_to_dir.values())
            {
                let build_dir = join_rel_parts(Path::new(""), dir_parts).join("build");
                if !clean_skip_dirs.contains(&build_dir) {
                    clean_skip_dirs.push(build_dir);
                }
            }
            for td in inc_rt.task_dests.values() {
                if !td.is_compiler {
                    continue;
                }
                if let RuntimeTaskDestKind::InsideRoot { rel, .. } = &td.dest {
                    if !rel.as_os_str().is_empty() && !clean_skip_dirs.contains(rel) {
                        clean_skip_dirs.push(rel.clone());
                    }
                }
            }
        }
    }
    copy_project_for_build_excluding(&cfg.project_dir, clean_guard.path(), &clean_skip_dirs)?;
    clear_explicit_class_dirs_in_clean_guard(clean_guard.path(), &explicit_class_dirs)?;
    let _meta_guard: Option<TempDirGuard>;
    let runtime_layout_paths: Option<(PathBuf, PathBuf, PathBuf)>;
    let clean_args = if !explicit_mode {
        let (meta, paths, init_str) = prepare_ic_runtime_meta("verify-ic-meta")?;
        _meta_guard = Some(meta);
        runtime_layout_paths = Some(paths);
        build_ic_gradle_args(
            &cfg.tasks,
            &cfg.gradle_args,
            &["--rerun-tasks", "--no-build-cache", "--init-script", &init_str],
        )
    } else {
        _meta_guard = None;
        runtime_layout_paths = None;
        build_ic_gradle_args(
            &cfg.tasks,
            &cfg.gradle_args,
            &["--rerun-tasks", "--no-build-cache"],
        )
    };
    let clean_out = runner(&GradleInvocation {
        work_dir: clean_guard.path().to_path_buf(),
        args: clean_args,
    })
    .context("clean Gradle build invocation failed")?;

    let effective = if !explicit_mode {
        let clean_runtime_layout = runtime_layout_paths.as_ref().and_then(
            |(root_map, nested_map, task_dests_map)| {
                parse_runtime_project_dirs_files(
                    clean_guard.path(),
                    root_map,
                    nested_map,
                    task_dests_map,
                )
            },
        );
        discover_effective_class_dirs_for_tasks(
            inc_guard.path(),
            clean_guard.path(),
            &cfg.tasks,
            &inc_out,
            &clean_out,
            inc_runtime_layout.as_ref(),
            clean_runtime_layout.as_ref(),
        )
    } else {
        let mut unique = BTreeSet::new();
        for d in &explicit_class_dirs {
            unique.insert(d.clone());
        }
        EffectiveClassDirs {
            dirs: unique.into_iter().collect(),
            unattributed_inc_dirs: Vec::new(),
            uninspectable_target_projects: Vec::new(),
            uninspectable_compiler_tasks: Vec::new(),
            discovery_errors: Vec::new(),
            layout_divergence_errors: Vec::new(),
        }
    };
    let effective_dirs = effective.dirs;
    let unattributed_inc_dirs = effective.unattributed_inc_dirs;
    let uninspectable_target_projects = effective.uninspectable_target_projects;
    let uninspectable_compiler_tasks = effective.uninspectable_compiler_tasks;
    let discovery_errors = effective.discovery_errors;
    let layout_divergence_errors = effective.layout_divergence_errors;

    let class_dirs_inspected: Vec<String> = effective_dirs
        .iter()
        .map(|p| to_posix_path(p))
        .collect();

    if inc_out.exit_code != 0 || clean_out.exit_code != 0 {
        let mut remediations = Vec::new();
        if inc_out.exit_code != 0 {
            remediations.push(format!(
                "Incremental build failed with exit code {}; run `./gradlew --rerun-tasks` to check if stale incremental state caused the compile failure.",
                inc_out.exit_code
            ));
        }
        if clean_out.exit_code != 0 {
            remediations.push(format!(
                "Clean build failed with exit code {}; fix the compilation error before verifying incremental compilation.",
                clean_out.exit_code
            ));
        }
        let summary = format!(
            "Build failure prevented class comparison (incremental exit={}, clean exit={}).",
            inc_out.exit_code, clean_out.exit_code
        );
        return Ok(VerifyIcReport {
            clean_matches_incremental: false,
            verdict: IcVerdict::Inconclusive,
            verdict_reason: format!(
                "a build failed (incremental exit={}, clean exit={}), so no classes were compared; a failed build is never a match",
                inc_out.exit_code, clean_out.exit_code
            ),
            total_findings: 0,
            scan_errors: Vec::new(),
            incremental_exit_code: inc_out.exit_code,
            clean_exit_code: clean_out.exit_code,
            class_dirs_inspected,
            classes_compared: 0,
            exact_raw_matches: 0,
            cp_reordered_identical_count: 0,
            findings: Vec::new(),
            truncated: false,
            remediations,
            summary,
        });
    }

    if !layout_divergence_errors.is_empty() {
        let verdict_reason = format!(
            "incremental and clean build layouts/outcomes could not be reconciled: {}",
            layout_divergence_errors.join("; ")
        );
        return Ok(VerifyIcReport {
            clean_matches_incremental: false,
            verdict: IcVerdict::Inconclusive,
            verdict_reason: verdict_reason.clone(),
            total_findings: 0,
            scan_errors: layout_divergence_errors,
            incremental_exit_code: inc_out.exit_code,
            clean_exit_code: clean_out.exit_code,
            class_dirs_inspected,
            classes_compared: 0,
            exact_raw_matches: 0,
            cp_reordered_identical_count: 0,
            findings: Vec::new(),
            truncated: false,
            remediations: vec![
                "Ensure incremental and clean builds resolve identical Gradle project directories, compiler task destinations, and task execution graphs, or pass explicit `--class-dir` paths."
                    .to_string(),
            ],
            summary: format!("Inconclusive: {verdict_reason}."),
        });
    }

    let mut cmp = if effective_dirs.is_empty() {
        IcComparisonSummary::default()
    } else {
        compare_compiled_trees_impl(
            inc_guard.path(),
            clean_guard.path(),
            &effective_dirs,
            explicit_mode,
            cfg.max_findings,
        )?
    };
    if !discovery_errors.is_empty() {
        cmp.scan_errors.extend(discovery_errors);
    }

    let compared_pairs = cmp.exact_raw_matches + cmp.cp_reordered_identical_count;
    let real_divergences = cmp.total_findings - cmp.class_parse_errors;
    let (verdict, verdict_reason) = if real_divergences > 0 {
        (
            IcVerdict::Diverged,
            format!(
                "{} class(es) differ between the incremental and the clean build",
                real_divergences
            ),
        )
    } else if !cmp.scan_errors.is_empty() {
        (
            IcVerdict::Inconclusive,
            format!(
                "{} scan error(s) prevented a complete comparison: {}",
                cmp.scan_errors.len(),
                cmp.scan_errors.join("; ")
            ),
        )
    } else if cmp.class_parse_errors > 0 {
        (
            IcVerdict::Inconclusive,
            format!(
                "{} class file(s) could not be read or parsed, so they were not compared",
                cmp.class_parse_errors
            ),
        )
    } else if !unattributed_inc_dirs.is_empty() {
        let names: Vec<String> = unattributed_inc_dirs
            .iter()
            .map(|p| to_posix_path(p))
            .collect();
        (
            IcVerdict::Inconclusive,
            format!(
                "incremental-only class dir(s) [{}] could not be attributed to a Gradle project path to verify whether they belong to the requested task graph; pass `--class-dir` explicitly",
                names.join(", ")
            ),
        )
    } else if !uninspectable_compiler_tasks.is_empty() || !uninspectable_target_projects.is_empty() {
        let mut details = Vec::new();
        if !uninspectable_compiler_tasks.is_empty() {
            details.push(format!(
                "executed compiler task(s) [{}] did not produce an inspectable class output",
                uninspectable_compiler_tasks.join(", ")
            ));
        }
        if !uninspectable_target_projects.is_empty() {
            details.push(format!(
                "targeted Gradle project(s) [{}] could not be inspected for compiled class outputs",
                uninspectable_target_projects.join(", ")
            ));
        }
        (
            IcVerdict::Inconclusive,
            format!("{}; pass `--class-dir` explicitly", details.join("; ")),
        )
    } else if compared_pairs == 0 {
        (
            IcVerdict::Inconclusive,
            format!(
                "no .class files were found to compare in {} class dir(s); check the tasks and --class-dir",
                effective_dirs.len()
            ),
        )
    } else {
        (
            IcVerdict::Match,
            format!("{compared_pairs} class(es) compared, none differ"),
        )
    };
    let clean_matches_incremental = verdict == IcVerdict::Match;

    let mut rem_set = BTreeSet::new();
    for f in &cmp.findings {
        rem_set.insert(f.remediation.clone());
    }
    if verdict == IcVerdict::Inconclusive
        && (!unattributed_inc_dirs.is_empty()
            || !uninspectable_target_projects.is_empty()
            || !uninspectable_compiler_tasks.is_empty())
    {
        rem_set.insert(
            "Pass explicit `--class-dir` paths for subprojects with custom `projectDir` / `buildDir` layouts and re-run `rewind build verify ic`."
                .to_string(),
        );
    }
    if cmp.truncated {
        rem_set.insert(format!(
            "Only {} of {} finding(s) are listed; re-run with a larger `--max-findings` to see them all.",
            cmp.findings.len(),
            cmp.total_findings
        ));
    }
    let remediations: Vec<String> = rem_set.into_iter().collect();

    let summary = match verdict {
        IcVerdict::Match => format!(
            "Incremental compilation matches clean build across {} classes ({} exact raw, {} CP-reordered identical, 0 false positives).",
            cmp.classes_compared, cmp.exact_raw_matches, cmp.cp_reordered_identical_count
        ),
        IcVerdict::Diverged => format!(
            "Incremental compilation diverged from clean build: {} finding(s) across {} classes ({} exact raw, {} CP-reordered identical){}.",
            cmp.total_findings,
            cmp.classes_compared,
            cmp.exact_raw_matches,
            cmp.cp_reordered_identical_count,
            if cmp.truncated { " [truncated]" } else { "" }
        ),
        IcVerdict::Inconclusive => format!(
            "Inconclusive: {verdict_reason} ({} classes seen, {} exact raw, {} CP-reordered identical).",
            cmp.classes_compared, cmp.exact_raw_matches, cmp.cp_reordered_identical_count
        ),
    };

    Ok(VerifyIcReport {
        clean_matches_incremental,
        verdict,
        verdict_reason,
        total_findings: cmp.total_findings,
        scan_errors: cmp.scan_errors,
        incremental_exit_code: inc_out.exit_code,
        clean_exit_code: clean_out.exit_code,
        class_dirs_inspected,
        classes_compared: cmp.classes_compared,
        exact_raw_matches: cmp.exact_raw_matches,
        cp_reordered_identical_count: cmp.cp_reordered_identical_count,
        findings: cmp.findings,
        truncated: cmp.truncated,
        remediations,
        summary,
    })
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Minimal JVMS `.class` builder supporting configurable CP insertion order and attributes.
    struct TestClassBuilder {
        cp_entries: Vec<Vec<u8>>,
        major_version: u16,
        minor_version: u16,
        access_flags: u16,
        this_class_idx: u16,
        super_class_idx: u16,
        interfaces: Vec<u16>,
        fields: Vec<TestField>,
        methods: Vec<TestMethod>,
        class_attrs: Vec<(u16, Vec<u8>)>,
    }

    struct TestField {
        access_flags: u16,
        name_idx: u16,
        desc_idx: u16,
        attrs: Vec<(u16, Vec<u8>)>,
    }

    struct TestMethod {
        access_flags: u16,
        name_idx: u16,
        desc_idx: u16,
        attrs: Vec<(u16, Vec<u8>)>,
    }

    impl TestClassBuilder {
        fn new() -> Self {
            Self {
                cp_entries: Vec::new(),
                major_version: 61, // JDK 17
                minor_version: 0,
                access_flags: 0x0021, // public super
                this_class_idx: 0,
                super_class_idx: 0,
                interfaces: Vec::new(),
                fields: Vec::new(),
                methods: Vec::new(),
                class_attrs: Vec::new(),
            }
        }

        fn push_cp(&mut self, raw: Vec<u8>) -> u16 {
            self.cp_entries.push(raw);
            self.cp_entries.len() as u16
        }

        fn add_utf8(&mut self, s: &str) -> u16 {
            self.add_utf8_bytes(s.as_bytes())
        }

        fn add_utf8_bytes(&mut self, bytes: &[u8]) -> u16 {
            let mut buf = vec![1u8];
            buf.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            buf.extend_from_slice(bytes);
            self.push_cp(buf)
        }

        fn add_int(&mut self, val: i32) -> u16 {
            let mut buf = vec![3u8];
            buf.extend_from_slice(&val.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_class(&mut self, name_idx: u16) -> u16 {
            let mut buf = vec![7u8];
            buf.extend_from_slice(&name_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_string(&mut self, utf8_idx: u16) -> u16 {
            let mut buf = vec![8u8];
            buf.extend_from_slice(&utf8_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_name_and_type(&mut self, name_idx: u16, desc_idx: u16) -> u16 {
            let mut buf = vec![12u8];
            buf.extend_from_slice(&name_idx.to_be_bytes());
            buf.extend_from_slice(&desc_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_methodref(&mut self, class_idx: u16, nat_idx: u16) -> u16 {
            let mut buf = vec![10u8];
            buf.extend_from_slice(&class_idx.to_be_bytes());
            buf.extend_from_slice(&nat_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_method_handle(&mut self, ref_kind: u8, ref_idx: u16) -> u16 {
            let mut buf = vec![15u8, ref_kind];
            buf.extend_from_slice(&ref_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_dynamic(&mut self, bsm_attr_idx: u16, nat_idx: u16) -> u16 {
            let mut buf = vec![17u8];
            buf.extend_from_slice(&bsm_attr_idx.to_be_bytes());
            buf.extend_from_slice(&nat_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_invoke_dynamic(&mut self, bsm_attr_idx: u16, nat_idx: u16) -> u16 {
            let mut buf = vec![18u8];
            buf.extend_from_slice(&bsm_attr_idx.to_be_bytes());
            buf.extend_from_slice(&nat_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_module(&mut self, name_idx: u16) -> u16 {
            let mut buf = vec![19u8];
            buf.extend_from_slice(&name_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn add_package(&mut self, name_idx: u16) -> u16 {
            let mut buf = vec![20u8];
            buf.extend_from_slice(&name_idx.to_be_bytes());
            self.push_cp(buf)
        }

        fn build(&self) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&CLASS_FILE_MAGIC.to_be_bytes());
            out.extend_from_slice(&self.minor_version.to_be_bytes());
            out.extend_from_slice(&self.major_version.to_be_bytes());
            out.extend_from_slice(&((self.cp_entries.len() + 1) as u16).to_be_bytes());
            for entry in &self.cp_entries {
                out.extend_from_slice(entry);
            }
            out.extend_from_slice(&self.access_flags.to_be_bytes());
            out.extend_from_slice(&self.this_class_idx.to_be_bytes());
            out.extend_from_slice(&self.super_class_idx.to_be_bytes());
            out.extend_from_slice(&(self.interfaces.len() as u16).to_be_bytes());
            for iface in &self.interfaces {
                out.extend_from_slice(&iface.to_be_bytes());
            }
            out.extend_from_slice(&(self.fields.len() as u16).to_be_bytes());
            for f in &self.fields {
                out.extend_from_slice(&f.access_flags.to_be_bytes());
                out.extend_from_slice(&f.name_idx.to_be_bytes());
                out.extend_from_slice(&f.desc_idx.to_be_bytes());
                out.extend_from_slice(&(f.attrs.len() as u16).to_be_bytes());
                for (name_idx, payload) in &f.attrs {
                    out.extend_from_slice(&name_idx.to_be_bytes());
                    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                    out.extend_from_slice(payload);
                }
            }
            out.extend_from_slice(&(self.methods.len() as u16).to_be_bytes());
            for m in &self.methods {
                out.extend_from_slice(&m.access_flags.to_be_bytes());
                out.extend_from_slice(&m.name_idx.to_be_bytes());
                out.extend_from_slice(&m.desc_idx.to_be_bytes());
                out.extend_from_slice(&(m.attrs.len() as u16).to_be_bytes());
                for (name_idx, payload) in &m.attrs {
                    out.extend_from_slice(&name_idx.to_be_bytes());
                    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                    out.extend_from_slice(payload);
                }
            }
            out.extend_from_slice(&(self.class_attrs.len() as u16).to_be_bytes());
            for (name_idx, payload) in &self.class_attrs {
                out.extend_from_slice(&name_idx.to_be_bytes());
                out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                out.extend_from_slice(payload);
            }
            out
        }
    }

    fn encode_code_attr(
        max_stack: u16,
        max_locals: u16,
        code: &[u8],
        line_number_table_attr: Option<(u16, u16, u16)>,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&max_stack.to_be_bytes());
        p.extend_from_slice(&max_locals.to_be_bytes());
        p.extend_from_slice(&(code.len() as u32).to_be_bytes());
        p.extend_from_slice(code);
        p.extend_from_slice(&0u16.to_be_bytes()); // exception_table_length
        match line_number_table_attr {
            Some((lnt_name_idx, start_pc, line_num)) => {
                p.extend_from_slice(&1u16.to_be_bytes());
                p.extend_from_slice(&lnt_name_idx.to_be_bytes());
                p.extend_from_slice(&6u32.to_be_bytes()); // length = 2 + 4
                p.extend_from_slice(&1u16.to_be_bytes()); // table_length
                p.extend_from_slice(&start_pc.to_be_bytes());
                p.extend_from_slice(&line_num.to_be_bytes());
            }
            None => {
                p.extend_from_slice(&0u16.to_be_bytes());
            }
        }
        p
    }

    fn encode_permitted_subclasses(subclasses: &[u16]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(subclasses.len() as u16).to_be_bytes());
        for &idx in subclasses {
            p.extend_from_slice(&idx.to_be_bytes());
        }
        p
    }

    fn encode_kotlin_metadata_attr(
        ann_type_idx: u16,
        k_name_idx: u16,
        k_val_idx: u16,
        d1_name_idx: u16,
        d1_str_idx: u16,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u16.to_be_bytes()); // num_annotations
        p.extend_from_slice(&ann_type_idx.to_be_bytes());
        p.extend_from_slice(&2u16.to_be_bytes()); // num_element_value_pairs
        // k = <int>
        p.extend_from_slice(&k_name_idx.to_be_bytes());
        p.push(b'I');
        p.extend_from_slice(&k_val_idx.to_be_bytes());
        // d1 = [ <str> ]
        p.extend_from_slice(&d1_name_idx.to_be_bytes());
        p.push(b'[');
        p.extend_from_slice(&1u16.to_be_bytes());
        p.push(b's');
        p.extend_from_slice(&d1_str_idx.to_be_bytes());
        p
    }

    fn build_sample_class(
        reordered_cp: bool,
        line_number: u16,
        const_val: i32,
        inline_str: &str,
        method_desc: &str,
        permitted_subs: &[&str],
        kotlin_d1: Option<&str>,
    ) -> Vec<u8> {
        let mut b = TestClassBuilder::new();
        let (
            utf8_this,
            utf8_super,
            utf8_const_val,
            utf8_code,
            utf8_lnt,
            utf8_field_name,
            utf8_field_desc,
            utf8_method_name,
            utf8_method_desc,
            utf8_str_lit,
            utf8_helper_cls,
            utf8_helper_m,
            utf8_helper_desc,
        ) = if !reordered_cp {
            (
                b.add_utf8("com/acme/Sample"),
                b.add_utf8("java/lang/Object"),
                b.add_utf8("ConstantValue"),
                b.add_utf8("Code"),
                b.add_utf8("LineNumberTable"),
                b.add_utf8("VERSION"),
                b.add_utf8("I"),
                b.add_utf8("greet"),
                b.add_utf8(method_desc),
                b.add_utf8(inline_str),
                b.add_utf8("com/acme/Helper"),
                b.add_utf8("log"),
                b.add_utf8("(Ljava/lang/String;)V"),
            )
        } else {
            // Reversed / scrambled CP insertion order!
            let _unused_padding = b.add_utf8("com/acme/UnusedPaddingForCpShift");
            let u_helper_desc = b.add_utf8("(Ljava/lang/String;)V");
            let u_helper_m = b.add_utf8("log");
            let u_helper_cls = b.add_utf8("com/acme/Helper");
            let u_str_lit = b.add_utf8(inline_str);
            let u_method_desc = b.add_utf8(method_desc);
            let u_method_name = b.add_utf8("greet");
            let u_field_desc = b.add_utf8("I");
            let u_field_name = b.add_utf8("VERSION");
            let u_lnt = b.add_utf8("LineNumberTable");
            let u_code = b.add_utf8("Code");
            let u_const_val = b.add_utf8("ConstantValue");
            let u_super = b.add_utf8("java/lang/Object");
            let u_this = b.add_utf8("com/acme/Sample");
            (
                u_this,
                u_super,
                u_const_val,
                u_code,
                u_lnt,
                u_field_name,
                u_field_desc,
                u_method_name,
                u_method_desc,
                u_str_lit,
                u_helper_cls,
                u_helper_m,
                u_helper_desc,
            )
        };

        let cls_this = b.add_class(utf8_this);
        let cls_super = b.add_class(utf8_super);
        let cls_helper = b.add_class(utf8_helper_cls);
        let nat_helper = b.add_name_and_type(utf8_helper_m, utf8_helper_desc);
        let mref_helper = b.add_methodref(cls_helper, nat_helper);
        let str_lit_idx = b.add_string(utf8_str_lit);
        let int_const_idx = b.add_int(const_val);

        b.this_class_idx = cls_this;
        b.super_class_idx = cls_super;

        // Static final field with ConstantValue
        b.fields.push(TestField {
            access_flags: 0x0019, // public static final
            name_idx: utf8_field_name,
            desc_idx: utf8_field_desc,
            attrs: vec![(utf8_const_val, int_const_idx.to_be_bytes().to_vec())],
        });

        // Bytecode: ldc <str_lit_idx>, invokestatic <mref_helper>, return
        let mut code = Vec::new();
        if str_lit_idx <= 255 {
            code.push(0x12); // ldc
            code.push(str_lit_idx as u8);
        } else {
            code.push(0x13); // ldc_w
            code.extend_from_slice(&str_lit_idx.to_be_bytes());
        }
        code.push(0xb8); // invokestatic
        code.extend_from_slice(&mref_helper.to_be_bytes());
        code.push(0xb1); // return

        let code_payload = encode_code_attr(1, 1, &code, Some((utf8_lnt, 0, line_number)));
        b.methods.push(TestMethod {
            access_flags: 0x0009,
            name_idx: utf8_method_name,
            desc_idx: utf8_method_desc,
            attrs: vec![(utf8_code, code_payload)],
        });

        if !permitted_subs.is_empty() {
            let ps_attr_name = b.add_utf8("PermittedSubclasses");
            let mut sub_indices = Vec::new();
            let iter: Box<dyn Iterator<Item = &&str>> = if reordered_cp {
                Box::new(permitted_subs.iter().rev())
            } else {
                Box::new(permitted_subs.iter())
            };
            for sub in iter {
                let u = b.add_utf8(sub);
                sub_indices.push(b.add_class(u));
            }
            b.class_attrs
                .push((ps_attr_name, encode_permitted_subclasses(&sub_indices)));
        }

        if let Some(d1_val) = kotlin_d1 {
            let rva_attr = b.add_utf8("RuntimeVisibleAnnotations");
            let km_type = b.add_utf8("Lkotlin/Metadata;");
            let k_name = b.add_utf8("k");
            let k_val = b.add_int(1);
            let d1_name = b.add_utf8("d1");
            let d1_val_idx = b.add_utf8(d1_val);
            b.class_attrs.push((
                rva_attr,
                encode_kotlin_metadata_attr(km_type, k_name, k_val, d1_name, d1_val_idx),
            ));
        }

        b.build()
    }

    #[test]
    fn test_zero_false_positives_on_cp_reorder_and_line_table() {
        let clean_bytes = build_sample_class(
            false,
            10,
            42,
            "hello",
            "()V",
            &["com/acme/SubA", "com/acme/SubB"],
            Some("meta-v1"),
        );
        let inc_bytes = build_sample_class(
            true,
            99,
            42,
            "hello",
            "()V",
            &["com/acme/SubA", "com/acme/SubB"],
            Some("meta-v1"),
        );

        let clean_fp = fingerprint_class_bytes(&clean_bytes).expect("parse clean class");
        let inc_fp = fingerprint_class_bytes(&inc_bytes).expect("parse inc class");

        assert_ne!(clean_fp.raw_sha256, inc_fp.raw_sha256);
        assert_eq!(clean_fp.abi_sha256, inc_fp.abi_sha256);
        assert_eq!(clean_fp.bytecode_sha256, inc_fp.bytecode_sha256);

        let inc_root = tempdir().unwrap();
        let clean_root = tempdir().unwrap();
        let rel_dir = PathBuf::from("build/classes/kotlin/main");
        fs::create_dir_all(inc_root.path().join(&rel_dir).join("com/acme")).unwrap();
        fs::create_dir_all(clean_root.path().join(&rel_dir).join("com/acme")).unwrap();
        fs::write(
            inc_root
                .path()
                .join(&rel_dir)
                .join("com/acme/Sample.class"),
            &inc_bytes,
        )
        .unwrap();
        fs::write(
            clean_root
                .path()
                .join(&rel_dir)
                .join("com/acme/Sample.class"),
            &clean_bytes,
        )
        .unwrap();

        let summary = compare_compiled_trees(inc_root.path(), clean_root.path(), &[], 128).unwrap();
        assert_eq!(summary.classes_compared, 1);
        assert_eq!(summary.exact_raw_matches, 0);
        assert_eq!(summary.cp_reordered_identical_count, 1);
        assert!(summary.findings.is_empty());
    }

    #[test]
    fn test_constant_value_drift() {
        let inc_bytes = build_sample_class(false, 10, 1, "hello", "()V", &[], None);
        let clean_bytes = build_sample_class(false, 10, 2, "hello", "()V", &[], None);

        let inc_fp = fingerprint_class_bytes(&inc_bytes).unwrap();
        let clean_fp = fingerprint_class_bytes(&clean_bytes).unwrap();

        let diff = compare_class_fingerprints(
            "build/classes/java/main/com/acme/Sample.class",
            "java",
            &inc_fp,
            &clean_fp,
        )
        .expect("expected ConstantValueDrift");
        assert_eq!(diff.kind, IcDiscrepancyKind::ConstantValueDrift);
        assert!(diff.details.iter().any(|d| d.contains("VERSION:I")));
    }

    #[test]
    fn test_inline_or_bytecode_drift_and_switch_alignment() {
        // Test 3a: ldc string constant drift
        let inc_bytes = build_sample_class(false, 10, 42, "v1", "()V", &[], None);
        let clean_bytes = build_sample_class(false, 10, 42, "v2", "()V", &[], None);
        let inc_fp = fingerprint_class_bytes(&inc_bytes).unwrap();
        let clean_fp = fingerprint_class_bytes(&clean_bytes).unwrap();

        let diff = compare_class_fingerprints(
            "build/classes/kotlin/main/com/acme/Sample.class",
            "kotlin",
            &inc_fp,
            &clean_fp,
        )
        .expect("expected InlineOrBytecodeDrift");
        assert_eq!(diff.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);
        assert!(diff.details.iter().any(|d| d.contains("greet()V")));

        // Test 3b: tableswitch & lookupswitch canonicalization with bipush change
        let mut b1 = TestClassBuilder::new();
        let u_this1 = b1.add_utf8("com/acme/Sw");
        let u_sup1 = b1.add_utf8("java/lang/Object");
        let u_code1 = b1.add_utf8("Code");
        let u_mn1 = b1.add_utf8("pick");
        let u_md1 = b1.add_utf8("(I)I");
        b1.this_class_idx = b1.add_class(u_this1);
        b1.super_class_idx = b1.add_class(u_sup1);
        // iload_1 (1B), tableswitch (pc=1 -> pad=2 -> default=20, low=0, high=1, off0=24, off1=27),
        // bipush 1 (2B), ireturn (1B)
        let sw_code_1 = vec![
            0x1b, // pc 0: iload_1
            0xaa, // pc 1: tableswitch
            0x00, 0x00, // padding to pc 4
            0, 0, 0, 20, // default
            0, 0, 0, 0, // low
            0, 0, 0, 1, // high
            0, 0, 0, 24, // off[0]
            0, 0, 0, 27, // off[1]
            0x10, 1, // bipush 1
            0xac, // ireturn
        ];
        b1.methods.push(TestMethod {
            access_flags: 0x0009,
            name_idx: u_mn1,
            desc_idx: u_md1,
            attrs: vec![(u_code1, encode_code_attr(2, 2, &sw_code_1, None))],
        });

        let mut b2 = TestClassBuilder::new();
        let u_this2 = b2.add_utf8("com/acme/Sw");
        let u_sup2 = b2.add_utf8("java/lang/Object");
        let u_code2 = b2.add_utf8("Code");
        let u_mn2 = b2.add_utf8("pick");
        let u_md2 = b2.add_utf8("(I)I");
        b2.this_class_idx = b2.add_class(u_this2);
        b2.super_class_idx = b2.add_class(u_sup2);
        let mut sw_code_2 = sw_code_1.clone();
        sw_code_2[25] = 2; // bipush 2
        b2.methods.push(TestMethod {
            access_flags: 0x0009,
            name_idx: u_mn2,
            desc_idx: u_md2,
            attrs: vec![(u_code2, encode_code_attr(2, 2, &sw_code_2, None))],
        });

        let fp1 = fingerprint_class_bytes(&b1.build()).unwrap();
        let fp2 = fingerprint_class_bytes(&b2.build()).unwrap();
        let sw_diff = compare_class_fingerprints(
            "build/classes/java/main/com/acme/Sw.class",
            "java",
            &fp1,
            &fp2,
        )
        .expect("expected InlineOrBytecodeDrift for bipush inside switch");
        assert_eq!(sw_diff.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);
    }

    #[test]
    fn test_abi_mismatch_permitted_subclasses_and_method_descriptor() {
        // Stale PermittedSubclasses
        let inc_bytes = build_sample_class(
            false,
            10,
            42,
            "hello",
            "()V",
            &["com/acme/SubA"],
            None,
        );
        let clean_bytes = build_sample_class(
            false,
            10,
            42,
            "hello",
            "()V",
            &["com/acme/SubA", "com/acme/SubB"],
            None,
        );
        let inc_fp = fingerprint_class_bytes(&inc_bytes).unwrap();
        let clean_fp = fingerprint_class_bytes(&clean_bytes).unwrap();
        let diff = compare_class_fingerprints(
            "build/classes/java/main/com/acme/Sample.class",
            "java",
            &inc_fp,
            &clean_fp,
        )
        .expect("expected AbiMismatch for PermittedSubclasses");
        assert_eq!(diff.kind, IcDiscrepancyKind::AbiMismatch);
        assert!(diff
            .details
            .iter()
            .any(|d| d.contains("PermittedSubclasses")));

        // Method descriptor change
        let inc_m = build_sample_class(false, 10, 42, "hello", "()V", &[], None);
        let clean_m = build_sample_class(false, 10, 42, "hello", "(I)V", &[], None);
        let m_diff = compare_class_fingerprints(
            "build/classes/java/main/com/acme/Sample.class",
            "java",
            &fingerprint_class_bytes(&inc_m).unwrap(),
            &fingerprint_class_bytes(&clean_m).unwrap(),
        )
        .expect("expected AbiMismatch for method descriptor");
        assert_eq!(m_diff.kind, IcDiscrepancyKind::AbiMismatch);
    }

    #[test]
    fn test_kotlin_metadata_drift() {
        let inc_bytes = build_sample_class(false, 10, 42, "hello", "()V", &[], Some("meta-v1"));
        let clean_bytes = build_sample_class(false, 10, 42, "hello", "()V", &[], Some("meta-v2"));
        let inc_fp = fingerprint_class_bytes(&inc_bytes).unwrap();
        let clean_fp = fingerprint_class_bytes(&clean_bytes).unwrap();

        let diff = compare_class_fingerprints(
            "build/classes/kotlin/main/com/acme/Sample.class",
            "kotlin",
            &inc_fp,
            &clean_fp,
        )
        .expect("expected KotlinMetadataDrift");
        assert_eq!(diff.kind, IcDiscrepancyKind::KotlinMetadataDrift);
        assert!(diff.details.iter().any(|d| d.contains("@kotlin.Metadata")));
    }

    #[test]
    fn test_missing_and_stale_extra_classes_in_trees() {
        let inc_root = tempdir().unwrap();
        let clean_root = tempdir().unwrap();
        let rel_dir = PathBuf::from("build/classes/java/main");
        fs::create_dir_all(inc_root.path().join(&rel_dir).join("com/acme")).unwrap();
        fs::create_dir_all(clean_root.path().join(&rel_dir).join("com/acme")).unwrap();

        let bytes = build_sample_class(false, 10, 42, "hello", "()V", &[], None);
        fs::write(
            inc_root
                .path()
                .join(&rel_dir)
                .join("com/acme/Orphan.class"),
            &bytes,
        )
        .unwrap();
        fs::write(
            clean_root
                .path()
                .join(&rel_dir)
                .join("com/acme/Generated.class"),
            &bytes,
        )
        .unwrap();

        let summary = compare_compiled_trees(inc_root.path(), clean_root.path(), &[], 128).unwrap();
        assert_eq!(summary.classes_compared, 2);
        assert_eq!(summary.findings.len(), 2);
        assert_eq!(
            summary.findings[0].kind,
            IcDiscrepancyKind::MissingInIncremental
        );
        assert_eq!(
            summary.findings[1].kind,
            IcDiscrepancyKind::StaleExtraInIncremental
        );
    }

    #[test]
    fn test_verify_incremental_compilation_with_mock_runner() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("build.gradle.kts"), "// root").unwrap();
        // Ensure `src` and `.git` are ignored by discover_compiled_class_dirs.
        fs::create_dir_all(project.path().join("src/main/build/classes/java/main")).unwrap();
        fs::create_dir_all(project.path().join(".git/build/classes/java/main")).unwrap();

        let inc_class = build_sample_class(true, 55, 10, "stale-inline", "()V", &[], None);
        let clean_class = build_sample_class(false, 12, 10, "fresh-inline", "()V", &[], None);
        let matching_class = build_sample_class(false, 10, 99, "same", "()V", &[], None);
        let matching_reordered = build_sample_class(true, 88, 99, "same", "()V", &[], None);

        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            ..Default::default()
        };

        let mut call_count = 0usize;
        let report = verify_incremental_compilation_with(&cfg, |inv| {
            call_count += 1;
            let class_dir = inv.work_dir.join("build/classes/kotlin/main/com/acme");
            fs::create_dir_all(&class_dir)?;
            if call_count == 1 {
                assert!(!inv.args.iter().any(|a| a == "--rerun-tasks"));
                fs::write(class_dir.join("Sample.class"), &inc_class)?;
                fs::write(class_dir.join("Stable.class"), &matching_reordered)?;
            } else {
                assert!(inv.args.iter().any(|a| a == "--rerun-tasks"));
                assert!(inv.args.iter().any(|a| a == "--no-build-cache"));
                fs::write(class_dir.join("Sample.class"), &clean_class)?;
                fs::write(class_dir.join("Stable.class"), &matching_class)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert_eq!(call_count, 2);
        assert!(!report.clean_matches_incremental);
        assert_eq!(report.incremental_exit_code, 0);
        assert_eq!(report.clean_exit_code, 0);
        assert_eq!(
            report.class_dirs_inspected,
            vec!["build/classes/kotlin/main".to_string()]
        );
        assert_eq!(report.classes_compared, 2);
        assert_eq!(report.exact_raw_matches, 0);
        assert_eq!(report.cp_reordered_identical_count, 1);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].kind, IcDiscrepancyKind::InlineOrBytecodeDrift);
        assert_eq!(report.findings[0].language_hint, "kotlin");
        assert!(!report.remediations.is_empty());

        let json = serde_json::to_string(&report).expect("serialize VerifyIcReport");
        assert!(json.contains("cleanMatchesIncremental"));
        assert_eq!(report.verdict, IcVerdict::Diverged);
        assert_eq!(report.total_findings, 1);
        assert!(json.contains("\"verdict\":\"diverged\""));
    }

    fn ok_output(exit_code: i32) -> GradleInvocationOutput {
        GradleInvocationOutput {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    /// Incremental run leaves a stale class body; clean run (`--rerun-tasks`) writes a different one.
    fn divergent_runner(inv: &GradleInvocation) -> Result<GradleInvocationOutput> {
        let class_dir = inv.work_dir.join("build/classes/java/main/com/acme");
        fs::create_dir_all(&class_dir)?;
        let bytes = if inv.args.iter().any(|a| a == "--rerun-tasks") {
            build_sample_class(false, 12, 10, "fresh", "()V", &[], None)
        } else {
            build_sample_class(false, 12, 10, "stale", "(I)V", &[], None)
        };
        fs::write(class_dir.join("A.class"), bytes)?;
        Ok(ok_output(0))
    }

    #[test]
    fn test_verify_ic_empty_tree_is_inconclusive_not_match() {
        let project = tempdir().unwrap();
        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            ..Default::default()
        };
        let report = verify_incremental_compilation_with(&cfg, |_| Ok(ok_output(0))).unwrap();
        assert_eq!(report.classes_compared, 0);
        assert_eq!(report.verdict, IcVerdict::Inconclusive);
        assert!(!report.clean_matches_incremental);
        assert!(report.verdict_reason.contains("no .class files"));

        // A failed build is never a match either.
        let report = verify_incremental_compilation_with(&cfg, |inv| {
            Ok(ok_output(if inv.args.iter().any(|a| a == "--rerun-tasks") { 1 } else { 0 }))
        })
        .unwrap();
        assert_eq!(report.verdict, IcVerdict::Inconclusive);
        assert!(!report.clean_matches_incremental);
    }

    #[test]
    fn test_verify_ic_truncated_to_zero_findings_still_diverged() {
        let project = tempdir().unwrap();
        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            max_findings: 0,
            ..Default::default()
        };
        let report = verify_incremental_compilation_with(&cfg, divergent_runner).unwrap();
        assert!(report.findings.is_empty());
        assert!(report.truncated);
        assert_eq!(report.total_findings, 1);
        assert_eq!(report.verdict, IcVerdict::Diverged);
        assert!(!report.clean_matches_incremental);
    }

    #[test]
    fn test_verify_ic_absolute_class_dir_is_resolved_against_both_roots() {
        let project = tempdir().unwrap();
        let abs_dir = project.path().join("build/classes/java/main");
        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            class_dirs: vec![abs_dir],
            ..Default::default()
        };
        let report = verify_incremental_compilation_with(&cfg, divergent_runner).unwrap();
        assert_eq!(
            report.class_dirs_inspected,
            vec!["build/classes/java/main".to_string()]
        );
        assert_eq!(report.verdict, IcVerdict::Diverged);
        assert_eq!(report.total_findings, 1);
        assert!(!report.clean_matches_incremental);

        // An explicit class dir that never appears is surfaced, not silently skipped.
        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            class_dirs: vec![PathBuf::from("does/not/exist")],
            ..Default::default()
        };
        let report = verify_incremental_compilation_with(&cfg, divergent_runner).unwrap();
        assert_eq!(report.verdict, IcVerdict::Inconclusive);
        assert_eq!(report.scan_errors.len(), 2);
    }

    #[test]
    fn test_verify_ic_rejects_class_dir_escaping_project_and_same_roots() {
        let project = tempdir().unwrap();
        let outside = tempdir().unwrap();
        for bad in [outside.path().to_path_buf(), PathBuf::from("../elsewhere/classes")] {
            let cfg = VerifyIcConfig {
                project_dir: project.path().to_path_buf(),
                class_dirs: vec![bad],
                ..Default::default()
            };
            let mut called = false;
            let err = verify_incremental_compilation_with(&cfg, |_| {
                called = true;
                Ok(ok_output(0))
            })
            .unwrap_err();
            assert!(!called, "no build may run for an invalid class dir");
            assert!(err.to_string().contains("project directory"), "{err}");
        }
        let err = compare_compiled_trees(project.path(), project.path(), &[], 8).unwrap_err();
        assert!(err.to_string().contains("same directory"), "{err}");
    }

    fn encode_single_string_annotation_attr(
        type_idx: u16,
        key_idx: u16,
        val_idx: u16,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u16.to_be_bytes()); // num_annotations
        p.extend_from_slice(&type_idx.to_be_bytes());
        p.extend_from_slice(&1u16.to_be_bytes()); // num_element_value_pairs
        p.extend_from_slice(&key_idx.to_be_bytes());
        p.push(b's');
        p.extend_from_slice(&val_idx.to_be_bytes());
        p
    }

    fn encode_single_param_annotation_attr(
        type_idx: u16,
        key_idx: u16,
        val_idx: u16,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.push(1u8); // num_parameters = 1
        p.extend_from_slice(&encode_single_string_annotation_attr(
            type_idx, key_idx, val_idx,
        ));
        p
    }

    #[allow(clippy::too_many_arguments)]
    fn build_annotated_class(
        reordered_cp: bool,
        field_val: &str,
        method_val: &str,
        param_val: &str,
        default_val: &str,
    ) -> Vec<u8> {
        let mut b = TestClassBuilder::new();
        if reordered_cp {
            let _pad1 = b.add_utf8("com/acme/ExtraPaddingOne");
            let _pad2 = b.add_utf8("com/acme/ExtraPaddingTwo");
        }
        let u_this = b.add_utf8("com/acme/Annotated");
        let u_super = b.add_utf8("java/lang/Object");
        let u_rva = b.add_utf8("RuntimeVisibleAnnotations");
        let u_ria = b.add_utf8("RuntimeInvisibleAnnotations");
        let u_rvpa = b.add_utf8("RuntimeVisibleParameterAnnotations");
        let u_ad = b.add_utf8("AnnotationDefault");
        let u_field = b.add_utf8("value");
        let u_fdesc = b.add_utf8("Ljava/lang/String;");
        let u_method = b.add_utf8("call");
        let u_mdesc = b.add_utf8("(Ljava/lang/String;)Ljava/lang/String;");
        let u_anno_type = b.add_utf8("Lcom/acme/Tag;");
        let u_key = b.add_utf8("value");
        let u_fval = b.add_utf8(field_val);
        let u_mval = b.add_utf8(method_val);
        let u_pval = b.add_utf8(param_val);
        let u_dval = b.add_utf8(default_val);

        b.this_class_idx = b.add_class(u_this);
        b.super_class_idx = b.add_class(u_super);

        b.fields.push(TestField {
            access_flags: 0x0001,
            name_idx: u_field,
            desc_idx: u_fdesc,
            attrs: vec![(
                u_rva,
                encode_single_string_annotation_attr(u_anno_type, u_key, u_fval),
            )],
        });

        let mut ad_payload = vec![b's'];
        ad_payload.extend_from_slice(&u_dval.to_be_bytes());
        b.methods.push(TestMethod {
            access_flags: 0x0401,
            name_idx: u_method,
            desc_idx: u_mdesc,
            attrs: vec![
                (
                    u_ria,
                    encode_single_string_annotation_attr(u_anno_type, u_key, u_mval),
                ),
                (
                    u_rvpa,
                    encode_single_param_annotation_attr(u_anno_type, u_key, u_pval),
                ),
                (u_ad, ad_payload),
            ],
        });

        b.build()
    }

    #[test]
    fn fingerprint_detects_method_field_param_annotation_and_default_changes() {
        let base = fingerprint_class_bytes(&build_annotated_class(
            false, "f1", "m1", "p1", "d1",
        ))
        .unwrap();

        // (a) Field RuntimeVisibleAnnotations change
        let field_changed = fingerprint_class_bytes(&build_annotated_class(
            false, "f2", "m1", "p1", "d1",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, field_changed.abi_sha256);

        // (b) Method RuntimeInvisibleAnnotations change
        let method_changed = fingerprint_class_bytes(&build_annotated_class(
            false, "f1", "m2", "p1", "d1",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, method_changed.abi_sha256);

        // (c) Method RuntimeVisibleParameterAnnotations change
        let param_changed = fingerprint_class_bytes(&build_annotated_class(
            false, "f1", "m1", "p2", "d1",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, param_changed.abi_sha256);

        // (d) AnnotationDefault change
        let default_changed = fingerprint_class_bytes(&build_annotated_class(
            false, "f1", "m1", "p1", "d2",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, default_changed.abi_sha256);

        // (e) CP-index-reordered identical annotations stay semantically identical
        let reordered = fingerprint_class_bytes(&build_annotated_class(
            true, "f1", "m1", "p1", "d1",
        ))
        .unwrap();
        assert_ne!(base.raw_sha256, reordered.raw_sha256);
        assert_eq!(base.abi_sha256, reordered.abi_sha256);
    }

    fn build_module_and_scala_class(
        exported_pkg: &str,
        required_mod: &str,
        scala_sig_bytes: &[u8],
    ) -> Vec<u8> {
        let mut b = TestClassBuilder::new();
        b.access_flags = 0x8000; // ACC_MODULE
        let u_this = b.add_utf8("module-info");
        let u_mod_attr = b.add_utf8("Module");
        let u_scala_attr = b.add_utf8("ScalaSig");
        let u_self_mod = b.add_utf8("com.acme.mod");
        let u_req_mod = b.add_utf8(required_mod);
        let u_exp_pkg = b.add_utf8(exported_pkg);

        let c_this = b.add_class(u_this);
        let m_self = b.add_module(u_self_mod);
        let m_req = b.add_module(u_req_mod);
        let p_exp = b.add_package(u_exp_pkg);

        b.this_class_idx = c_this;
        b.super_class_idx = 0;

        let mut mod_payload = Vec::new();
        mod_payload.extend_from_slice(&m_self.to_be_bytes());
        mod_payload.extend_from_slice(&0u16.to_be_bytes()); // module_flags
        mod_payload.extend_from_slice(&0u16.to_be_bytes()); // module_version_index
        // requires_count = 1
        mod_payload.extend_from_slice(&1u16.to_be_bytes());
        mod_payload.extend_from_slice(&m_req.to_be_bytes());
        mod_payload.extend_from_slice(&0u16.to_be_bytes()); // requires_flags
        mod_payload.extend_from_slice(&0u16.to_be_bytes()); // requires_version_index
        // exports_count = 1
        mod_payload.extend_from_slice(&1u16.to_be_bytes());
        mod_payload.extend_from_slice(&p_exp.to_be_bytes());
        mod_payload.extend_from_slice(&0u16.to_be_bytes()); // exports_flags
        mod_payload.extend_from_slice(&0u16.to_be_bytes()); // exports_to_count
        // opens_count, uses_count, provides_count = 0
        mod_payload.extend_from_slice(&0u16.to_be_bytes());
        mod_payload.extend_from_slice(&0u16.to_be_bytes());
        mod_payload.extend_from_slice(&0u16.to_be_bytes());

        b.class_attrs.push((u_mod_attr, mod_payload));
        b.class_attrs
            .push((u_scala_attr, scala_sig_bytes.to_vec()));
        b.build()
    }

    #[test]
    fn fingerprint_detects_module_and_scalasig_payload_changes() {
        let base = fingerprint_class_bytes(&build_module_and_scala_class(
            "com/acme/api",
            "java.sql",
            b"scala-sig-v1",
        ))
        .unwrap();

        let export_changed = fingerprint_class_bytes(&build_module_and_scala_class(
            "com/acme/internal",
            "java.sql",
            b"scala-sig-v1",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, export_changed.abi_sha256);

        let requires_changed = fingerprint_class_bytes(&build_module_and_scala_class(
            "com/acme/api",
            "java.logging",
            b"scala-sig-v1",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, requires_changed.abi_sha256);

        let scala_changed = fingerprint_class_bytes(&build_module_and_scala_class(
            "com/acme/api",
            "java.sql",
            b"scala-sig-v2",
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, scala_changed.abi_sha256);
    }

    #[test]
    fn verify_ic_does_not_mutate_live_project_dir_and_passes_no_daemon() {
        let project = tempdir().unwrap();
        let tracked_file = project.path().join("src/main/java/App.java");
        fs::create_dir_all(tracked_file.parent().unwrap()).unwrap();
        fs::write(&tracked_file, "class App { int x = 1; }").unwrap();

        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            ..Default::default()
        };

        let mut invocations = Vec::new();
        let report = verify_incremental_compilation_with(&cfg, |inv| {
            invocations.push((inv.work_dir.clone(), inv.args.clone()));
            assert_ne!(
                inv.work_dir,
                project.path(),
                "build must run in an isolated clone, never cfg.project_dir"
            );
            assert!(
                inv.args.iter().any(|a| a == "--no-daemon"),
                "expected --no-daemon in {:?}",
                inv.args
            );
            assert!(
                inv.args.iter().any(|a| a == "--console=plain"),
                "expected --console=plain in {:?}",
                inv.args
            );
            // Simulate mutating the workspace during the build.
            fs::write(inv.work_dir.join("src/main/java/App.java"), "mutated")?;
            let class_dir = inv.work_dir.join("build/classes/java/main/com/acme");
            fs::create_dir_all(&class_dir)?;
            let bytes = build_sample_class(false, 10, 42, "ok", "()V", &[], None);
            fs::write(class_dir.join("App.class"), bytes)?;
            Ok(ok_output(0))
        })
        .unwrap();

        assert_eq!(invocations.len(), 2);
        assert_eq!(report.verdict, IcVerdict::Match);
        assert_eq!(
            fs::read_to_string(&tracked_file).unwrap(),
            "class App { int x = 1; }"
        );
        assert!(!project.path().join("build").exists());
    }

    #[test]
    fn test_verify_ic_preserves_stale_classes_in_inc_guard_and_detects_divergence() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("build.gradle.kts"), "// root").unwrap();
        fs::create_dir_all(project.path().join("src/main/java")).unwrap();
        fs::write(project.path().join("src/main/java/App.java"), "class App {}").unwrap();

        // Pre-existing stale classes and incremental Gradle state in project_dir.
        let pre_classes = project.path().join("build/classes/java/main/com/acme");
        fs::create_dir_all(&pre_classes).unwrap();
        let stale_bytes = build_sample_class(false, 10, 42, "stale", "()V", &[], None);
        let fresh_bytes = build_sample_class(false, 10, 42, "fresh", "()V", &[], None);
        fs::write(pre_classes.join("StaleOrphan.class"), &stale_bytes).unwrap();
        fs::write(pre_classes.join("App.class"), &stale_bytes).unwrap();

        fs::create_dir_all(project.path().join(".gradle/8.0/executionHistory")).unwrap();
        fs::write(
            project
                .path()
                .join(".gradle/8.0/executionHistory/executionHistory.bin"),
            b"inc-state",
        )
        .unwrap();
        fs::write(project.path().join(".gradle/8.0/daemon.lock"), "locked").unwrap();
        fs::write(project.path().join("versions.lock"), "com.acme:lib=1.0.0\n").unwrap();
        fs::create_dir_all(project.path().join(".git")).unwrap();
        fs::write(project.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(project.path().join(".rewind/runs")).unwrap();
        fs::write(project.path().join(".rewind/runs/r.json"), "{}").unwrap();

        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            ..Default::default()
        };

        let mut call_count = 0usize;
        let report = verify_incremental_compilation_with(&cfg, |inv| {
            call_count += 1;
            if call_count == 1 {
                // Incremental run must start with preserved build/ & .gradle/ state, .git, and
                // non-transient lockfiles, while excluding .rewind and .gradle/*.lock.
                assert!(inv
                    .work_dir
                    .join("build/classes/java/main/com/acme/StaleOrphan.class")
                    .is_file());
                assert!(inv
                    .work_dir
                    .join("build/classes/java/main/com/acme/App.class")
                    .is_file());
                assert!(inv
                    .work_dir
                    .join(".gradle/8.0/executionHistory/executionHistory.bin")
                    .is_file());
                assert!(inv.work_dir.join(".git/HEAD").is_file());
                assert!(inv.work_dir.join("versions.lock").is_file());
                assert!(!inv.work_dir.join(".gradle/8.0/daemon.lock").exists());
                assert!(!inv.work_dir.join(".rewind").exists());
                // Incremental build skips recompiling stale files (no-op).
            } else {
                // Clean run starts with build/ and .gradle/ stripped, while preserving .git & versions.lock.
                assert!(!inv.work_dir.join("build").exists());
                assert!(!inv.work_dir.join(".gradle").exists());
                assert!(inv.work_dir.join(".git/HEAD").is_file());
                assert!(inv.work_dir.join("versions.lock").is_file());
                let clean_dir = inv.work_dir.join("build/classes/java/main/com/acme");
                fs::create_dir_all(&clean_dir)?;
                fs::write(clean_dir.join("App.class"), &fresh_bytes)?;
            }
            Ok(ok_output(0))
        })
        .unwrap();

        assert_eq!(call_count, 2);
        assert_eq!(report.verdict, IcVerdict::Diverged);
        assert!(!report.clean_matches_incremental);
        assert_eq!(report.total_findings, 2);
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == IcDiscrepancyKind::InlineOrBytecodeDrift
                && f.relative_class_path.ends_with("App.class")));
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == IcDiscrepancyKind::StaleExtraInIncremental
                && f.relative_class_path.ends_with("StaleOrphan.class")));
    }

    #[test]
    fn test_verify_ic_rejects_defeating_gradle_flags_as_inconclusive() {
        let project = tempdir().unwrap();
        for flag in ["--rerun-tasks", "--dry-run", "-m"] {
            let cfg = VerifyIcConfig {
                project_dir: project.path().to_path_buf(),
                gradle_args: vec![flag.to_string()],
                ..Default::default()
            };
            let report = verify_incremental_compilation_with(&cfg, |_| {
                panic!("runner must not be called when '{flag}' is present")
            })
            .unwrap();
            assert_eq!(report.verdict, IcVerdict::Inconclusive);
            assert!(!report.clean_matches_incremental);
            assert!(report.verdict_reason.contains(flag), "{}", report.verdict_reason);
        }
    }

    fn encode_empty_type_annotation_attr(
        type_idx: u16,
        key_idx: u16,
        val_idx: u16,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u16.to_be_bytes()); // num_annotations
        p.push(0x13); // target_type = 0x13 (empty_target for field / record_component)
        p.push(0); // type_path.path_length = 0
        p.extend_from_slice(&type_idx.to_be_bytes());
        p.extend_from_slice(&1u16.to_be_bytes()); // num_element_value_pairs
        p.extend_from_slice(&key_idx.to_be_bytes());
        p.push(b's');
        p.extend_from_slice(&val_idx.to_be_bytes());
        p
    }

    fn build_record_class_with_component_annotations(
        reordered_cp: bool,
        rva_val: Option<&str>,
        ria_val: Option<&str>,
        rvta_val: Option<&str>,
        rita_val: Option<&str>,
    ) -> Vec<u8> {
        let mut b = TestClassBuilder::new();
        if reordered_cp {
            let _pad1 = b.add_utf8("com/acme/RecordCpPaddingA");
            let _pad2 = b.add_utf8("com/acme/RecordCpPaddingB");
        }
        let u_this = b.add_utf8("com/acme/Person");
        let u_super = b.add_utf8("java/lang/Record");
        let u_record = b.add_utf8("Record");
        let u_comp_name = b.add_utf8("name");
        let u_comp_desc = b.add_utf8("Ljava/lang/String;");
        let u_sig_attr = b.add_utf8("Signature");
        let u_sig_val = b.add_utf8("Ljava/lang/String;");
        let u_rva = b.add_utf8("RuntimeVisibleAnnotations");
        let u_ria = b.add_utf8("RuntimeInvisibleAnnotations");
        let u_rvta = b.add_utf8("RuntimeVisibleTypeAnnotations");
        let u_rita = b.add_utf8("RuntimeInvisibleTypeAnnotations");
        let u_anno_type = b.add_utf8("Lcom/acme/Ann;");
        let u_type_anno_type = b.add_utf8("Lcom/acme/TypeAnn;");
        let u_key = b.add_utf8("value");

        let mut comp_attrs: Vec<(u16, Vec<u8>)> =
            vec![(u_sig_attr, u_sig_val.to_be_bytes().to_vec())];
        if let Some(v) = rva_val {
            let val_idx = b.add_utf8(v);
            comp_attrs.push((
                u_rva,
                encode_single_string_annotation_attr(u_anno_type, u_key, val_idx),
            ));
        }
        if let Some(v) = ria_val {
            let val_idx = b.add_utf8(v);
            comp_attrs.push((
                u_ria,
                encode_single_string_annotation_attr(u_anno_type, u_key, val_idx),
            ));
        }
        if let Some(v) = rvta_val {
            let val_idx = b.add_utf8(v);
            comp_attrs.push((
                u_rvta,
                encode_empty_type_annotation_attr(u_type_anno_type, u_key, val_idx),
            ));
        }
        if let Some(v) = rita_val {
            let val_idx = b.add_utf8(v);
            comp_attrs.push((
                u_rita,
                encode_empty_type_annotation_attr(u_type_anno_type, u_key, val_idx),
            ));
        }

        b.this_class_idx = b.add_class(u_this);
        b.super_class_idx = b.add_class(u_super);
        b.access_flags = 0x0031; // public final super

        let mut record_payload = Vec::new();
        record_payload.extend_from_slice(&1u16.to_be_bytes()); // components_count = 1
        record_payload.extend_from_slice(&u_comp_name.to_be_bytes());
        record_payload.extend_from_slice(&u_comp_desc.to_be_bytes());
        record_payload.extend_from_slice(&(comp_attrs.len() as u16).to_be_bytes());
        for (attr_name_idx, payload) in comp_attrs {
            record_payload.extend_from_slice(&attr_name_idx.to_be_bytes());
            record_payload.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            record_payload.extend_from_slice(&payload);
        }
        b.class_attrs.push((u_record, record_payload));
        b.build()
    }

    #[test]
    fn test_record_component_annotations_fingerprinted_and_diffed() {
        let base_bytes = build_record_class_with_component_annotations(
            false,
            Some("v1"),
            Some("i1"),
            Some("vt1"),
            Some("it1"),
        );
        let reordered_bytes = build_record_class_with_component_annotations(
            true,
            Some("v1"),
            Some("i1"),
            Some("vt1"),
            Some("it1"),
        );
        let base_fp = fingerprint_class_bytes(&base_bytes).unwrap();
        let reordered_fp = fingerprint_class_bytes(&reordered_bytes).unwrap();

        assert_ne!(base_fp.raw_sha256, reordered_fp.raw_sha256);
        assert_eq!(base_fp.abi_sha256, reordered_fp.abi_sha256);
        assert!(
            compare_class_fingerprints("Person.class", "java", &reordered_fp, &base_fp).is_none()
        );

        let variants = [
            build_record_class_with_component_annotations(
                false,
                Some("v2"),
                Some("i1"),
                Some("vt1"),
                Some("it1"),
            ),
            build_record_class_with_component_annotations(
                false,
                Some("v1"),
                Some("i2"),
                Some("vt1"),
                Some("it1"),
            ),
            build_record_class_with_component_annotations(
                false,
                Some("v1"),
                Some("i1"),
                Some("vt2"),
                Some("it1"),
            ),
            build_record_class_with_component_annotations(
                false,
                Some("v1"),
                Some("i1"),
                Some("vt1"),
                Some("it2"),
            ),
            build_record_class_with_component_annotations(
                false,
                None,
                Some("i1"),
                Some("vt1"),
                Some("it1"),
            ),
        ];

        for variant in variants {
            let var_fp = fingerprint_class_bytes(&variant).unwrap();
            assert_ne!(base_fp.abi_sha256, var_fp.abi_sha256);
            let diff = compare_class_fingerprints("Person.class", "java", &var_fp, &base_fp)
                .expect("expected AbiMismatch for record component annotation change");
            assert_eq!(diff.kind, IcDiscrepancyKind::AbiMismatch);
            assert!(
                diff.details.iter().any(|d| d.contains("Record components differ")),
                "{:?}",
                diff.details
            );
        }
    }

    #[test]
    fn ic01_excludes_and_clears_explicit_class_dir_in_clean_guard_while_preserving_inc_guard() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("build.gradle.kts"), "// custom output dir").unwrap();
        fs::create_dir_all(project.path().join("src/main/java")).unwrap();
        fs::write(project.path().join("src/main/java/App.java"), "class App {}").unwrap();

        let custom_classes = project.path().join("out/classes/com/acme");
        fs::create_dir_all(&custom_classes).unwrap();
        let stale_bytes = build_sample_class(false, 10, 42, "stale", "()V", &[], None);
        let fresh_bytes = build_sample_class(false, 10, 42, "fresh", "()V", &[], None);
        fs::write(custom_classes.join("StaleOrphan.class"), &stale_bytes).unwrap();
        fs::write(custom_classes.join("App.class"), &stale_bytes).unwrap();

        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            class_dirs: vec![PathBuf::from("out/classes")],
            ..Default::default()
        };

        let mut call_count = 0usize;
        let report = verify_incremental_compilation_with(&cfg, |inv| {
            call_count += 1;
            if call_count == 1 {
                // Incremental run must preserve existing custom out/classes state.
                assert!(inv
                    .work_dir
                    .join("out/classes/com/acme/StaleOrphan.class")
                    .is_file());
                assert!(inv.work_dir.join("out/classes/com/acme/App.class").is_file());
            } else {
                // Clean run must NOT receive stale classes from out/classes.
                assert!(
                    !inv.work_dir.join("out/classes").exists(),
                    "clean_guard must not contain stale explicit --class-dir"
                );
                let clean_dir = inv.work_dir.join("out/classes/com/acme");
                fs::create_dir_all(&clean_dir)?;
                fs::write(clean_dir.join("App.class"), &fresh_bytes)?;
            }
            Ok(ok_output(0))
        })
        .unwrap();

        assert_eq!(call_count, 2);
        assert_eq!(report.verdict, IcVerdict::Diverged);
        assert!(!report.clean_matches_incremental);
        assert_eq!(report.total_findings, 2);
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == IcDiscrepancyKind::StaleExtraInIncremental
                && f.relative_class_path.ends_with("StaleOrphan.class")));
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == IcDiscrepancyKind::InlineOrBytecodeDrift
                && f.relative_class_path.ends_with("App.class")));

        // Safety check: `--class-dir .` must never remove the clean workspace or its sources.
        let dot_proj = tempdir().unwrap();
        fs::create_dir_all(dot_proj.path().join("src/main/java")).unwrap();
        fs::write(dot_proj.path().join("src/main/java/App.java"), "class App {}").unwrap();
        fs::write(dot_proj.path().join("StaleRoot.class"), &stale_bytes).unwrap();
        let dot_cfg = VerifyIcConfig {
            project_dir: dot_proj.path().to_path_buf(),
            class_dirs: vec![PathBuf::from(".")],
            ..Default::default()
        };
        let mut dot_call = 0usize;
        let dot_report = verify_incremental_compilation_with(&dot_cfg, |inv| {
            dot_call += 1;
            assert!(inv.work_dir.join("src/main/java/App.java").is_file());
            if dot_call == 1 {
                assert!(inv.work_dir.join("StaleRoot.class").is_file());
            } else {
                assert!(!inv.work_dir.join("StaleRoot.class").exists());
                fs::write(inv.work_dir.join("App.class"), &fresh_bytes)?;
            }
            Ok(ok_output(0))
        })
        .unwrap();
        assert_eq!(dot_report.verdict, IcVerdict::Diverged);
        assert!(!dot_report.clean_matches_incremental);
    }

    fn build_class_with_stack_map_table(
        reordered_cp: bool,
        obj_var_class: &str,
        include_smt: bool,
        extra_same_frame_delta: Option<u8>,
    ) -> Vec<u8> {
        let mut b = TestClassBuilder::new();
        let (u_this, u_super, u_code, u_smt, u_mname, u_mdesc, obj_cls_idx) = if !reordered_cp {
            let ut = b.add_utf8("com/acme/SmtSample");
            let us = b.add_utf8("java/lang/Object");
            let uc = b.add_utf8("Code");
            let usmt = b.add_utf8("StackMapTable");
            let umn = b.add_utf8("work");
            let umd = b.add_utf8("(Ljava/lang/Object;)V");
            let u_obj_cls = b.add_utf8(obj_var_class);
            let ocls = b.add_class(u_obj_cls);
            (ut, us, uc, usmt, umn, umd, ocls)
        } else {
            let _pad = b.add_utf8("com/acme/PaddingToShiftCpIndices");
            let u_obj_cls = b.add_utf8(obj_var_class);
            let ocls = b.add_class(u_obj_cls);
            let umd = b.add_utf8("(Ljava/lang/Object;)V");
            let umn = b.add_utf8("work");
            let usmt = b.add_utf8("StackMapTable");
            let uc = b.add_utf8("Code");
            let us = b.add_utf8("java/lang/Object");
            let ut = b.add_utf8("com/acme/SmtSample");
            (ut, us, uc, usmt, umn, umd, ocls)
        };

        b.this_class_idx = b.add_class(u_this);
        b.super_class_idx = b.add_class(u_super);
        b.access_flags = 0x0021;

        // Bytecode: return (0xB1)
        let code = [0xB1u8];
        let mut code_payload = Vec::new();
        code_payload.extend_from_slice(&1u16.to_be_bytes()); // max_stack
        code_payload.extend_from_slice(&2u16.to_be_bytes()); // max_locals
        code_payload.extend_from_slice(&(code.len() as u32).to_be_bytes());
        code_payload.extend_from_slice(&code);
        code_payload.extend_from_slice(&0u16.to_be_bytes()); // exception_table_length

        if include_smt {
            let mut smt = Vec::new();
            let entry_count: u16 = if extra_same_frame_delta.is_some() { 2 } else { 1 };
            smt.extend_from_slice(&entry_count.to_be_bytes());
            // full_frame (255): offset_delta=0, 1 local Object_variable_info(obj_cls_idx), 0 stack
            smt.push(255u8);
            smt.extend_from_slice(&0u16.to_be_bytes());
            smt.extend_from_slice(&1u16.to_be_bytes());
            smt.push(7u8); // ITEM_Object
            smt.extend_from_slice(&obj_cls_idx.to_be_bytes());
            smt.extend_from_slice(&0u16.to_be_bytes());
            if let Some(delta) = extra_same_frame_delta {
                smt.push(delta & 0x3F);
            }
            code_payload.extend_from_slice(&1u16.to_be_bytes()); // sub-attributes count
            code_payload.extend_from_slice(&u_smt.to_be_bytes());
            code_payload.extend_from_slice(&(smt.len() as u32).to_be_bytes());
            code_payload.extend_from_slice(&smt);
        } else {
            code_payload.extend_from_slice(&0u16.to_be_bytes());
        }

        b.methods.push(TestMethod {
            access_flags: 0x0009, // public static
            name_idx: u_mname,
            desc_idx: u_mdesc,
            attrs: vec![(u_code, code_payload)],
        });
        b.build()
    }

    #[test]
    fn ic01_stack_map_table_is_canonicalized_symbolically_and_detects_stale_frames() {
        // 1. Reordered CP with identical symbolic StackMapTable Object_variable_info -> CpReorderedIdentical.
        let clean_bytes =
            build_class_with_stack_map_table(false, "com/acme/NewType", true, Some(4));
        let reordered_bytes =
            build_class_with_stack_map_table(true, "com/acme/NewType", true, Some(4));

        // 2. Stale Object_variable_info class reference ("com/acme/OldType" vs "com/acme/NewType") -> Diverged.
        let stale_obj_bytes =
            build_class_with_stack_map_table(false, "com/acme/OldType", true, Some(4));

        // 3. Differing frame structure / offset delta or missing StackMapTable -> Diverged.
        let diff_frame_bytes =
            build_class_with_stack_map_table(false, "com/acme/NewType", true, Some(9));
        let missing_smt_bytes =
            build_class_with_stack_map_table(false, "com/acme/NewType", false, None);

        let clean_fp = fingerprint_class_bytes(&clean_bytes).unwrap();
        let reordered_fp = fingerprint_class_bytes(&reordered_bytes).unwrap();
        assert_ne!(clean_fp.raw_sha256, reordered_fp.raw_sha256);
        assert!(compare_class_fingerprints("SmtSample.class", "java", &reordered_fp, &clean_fp).is_none());

        for (label, stale_bytes) in [
            ("stale Object_variable_info", &stale_obj_bytes),
            ("different same_frame delta", &diff_frame_bytes),
            ("missing StackMapTable", &missing_smt_bytes),
        ] {
            let stale_fp = fingerprint_class_bytes(stale_bytes).unwrap();
            let diff = compare_class_fingerprints("SmtSample.class", "java", &stale_fp, &clean_fp)
                .unwrap_or_else(|| panic!("expected bytecode discrepancy for {label}"));
            assert_eq!(diff.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);
        }

        // End-to-end tree comparison: CP-reordered matches as CpReorderedIdentical, stale SMT diverges.
        let dir_reordered = tempdir().unwrap();
        let dir_stale = tempdir().unwrap();
        let dir_clean = tempdir().unwrap();
        let rel = PathBuf::from("build/classes/java/main/com/acme/SmtSample.class");
        for (root, bytes) in [
            (dir_reordered.path(), &reordered_bytes),
            (dir_stale.path(), &stale_obj_bytes),
            (dir_clean.path(), &clean_bytes),
        ] {
            let p = root.join(&rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        }

        let match_cmp =
            compare_compiled_trees(dir_reordered.path(), dir_clean.path(), &[], 16).unwrap();
        assert_eq!(match_cmp.total_findings, 0);
        assert_eq!(match_cmp.cp_reordered_identical_count, 1);

        let stale_cmp =
            compare_compiled_trees(dir_stale.path(), dir_clean.path(), &[], 16).unwrap();
        assert_eq!(stale_cmp.cp_reordered_identical_count, 0);
        assert_eq!(stale_cmp.total_findings, 1);
        assert_eq!(
            stale_cmp.findings[0].kind,
            IcDiscrepancyKind::InlineOrBytecodeDrift
        );
    }

    #[test]
    fn i_stat_06_distinguishes_lone_surrogates_across_ldc_const_value_annotations_and_kotlin_metadata() {
        let mutf8_d800: &[u8] = &[0xED, 0xA0, 0x80]; // "\uD800"
        let mutf8_d801: &[u8] = &[0xED, 0xA0, 0x81]; // "\uD801"
        let mutf8_fffd: &[u8] = &[0xEF, 0xBF, 0xBD]; // "\uFFFD"

        let build_surrogate_class = |pad_cp: bool,
                                     ldc_bytes: &[u8],
                                     const_bytes: &[u8],
                                     anno_bytes: &[u8],
                                     km_bytes: &[u8]| {
            let mut b = TestClassBuilder::new();
            if pad_cp {
                let _ = b.add_utf8("com/acme/Pad1");
                let _ = b.add_utf8("com/acme/Pad2");
            }
            let u_this = b.add_utf8("com/acme/Surrogate");
            let u_sup = b.add_utf8("java/lang/Object");
            let u_const_attr = b.add_utf8("ConstantValue");
            let u_code_attr = b.add_utf8("Code");
            let u_rva = b.add_utf8("RuntimeVisibleAnnotations");
            let u_fname = b.add_utf8("TAG");
            let u_fdesc = b.add_utf8("Ljava/lang/String;");
            let u_mname = b.add_utf8("run");
            let u_mdesc = b.add_utf8("()Ljava/lang/String;");
            let u_ann_type = b.add_utf8("Lcom/acme/Ann;");
            let u_ann_key = b.add_utf8("value");
            let u_km_type = b.add_utf8("Lkotlin/Metadata;");
            let u_k_key = b.add_utf8("k");
            let u_d1_key = b.add_utf8("d1");
            let u_k_val = b.add_int(1);

            let u_ldc = b.add_utf8_bytes(ldc_bytes);
            let s_ldc = b.add_string(u_ldc);
            let u_const = b.add_utf8_bytes(const_bytes);
            let s_const = b.add_string(u_const);
            let u_anno = b.add_utf8_bytes(anno_bytes);
            let u_km = b.add_utf8_bytes(km_bytes);

            b.this_class_idx = b.add_class(u_this);
            b.super_class_idx = b.add_class(u_sup);

            b.fields.push(TestField {
                access_flags: 0x0019,
                name_idx: u_fname,
                desc_idx: u_fdesc,
                attrs: vec![
                    (u_const_attr, s_const.to_be_bytes().to_vec()),
                    (
                        u_rva,
                        encode_single_string_annotation_attr(u_ann_type, u_ann_key, u_anno),
                    ),
                ],
            });

            let code = [0x12, s_ldc as u8, 0xb0]; // ldc, areturn
            b.methods.push(TestMethod {
                access_flags: 0x0009,
                name_idx: u_mname,
                desc_idx: u_mdesc,
                attrs: vec![(u_code_attr, encode_code_attr(1, 1, &code, None))],
            });

            b.class_attrs.push((
                u_rva,
                encode_kotlin_metadata_attr(u_km_type, u_k_key, u_k_val, u_d1_key, u_km),
            ));
            b.build()
        };

        let base = fingerprint_class_bytes(&build_surrogate_class(
            false, mutf8_d800, mutf8_d800, mutf8_d800, mutf8_d800,
        ))
        .unwrap();
        let reordered = fingerprint_class_bytes(&build_surrogate_class(
            true, mutf8_d800, mutf8_d800, mutf8_d800, mutf8_d800,
        ))
        .unwrap();
        assert_eq!(base.abi_sha256, reordered.abi_sha256);
        assert_eq!(base.bytecode_sha256, reordered.bytecode_sha256);
        assert!(compare_class_fingerprints("Surrogate.class", "java", &reordered, &base).is_none());

        // 1. ldc "\uD800" vs "\uD801" vs "\uFFFD"
        let diff_ldc_801 = fingerprint_class_bytes(&build_surrogate_class(
            false, mutf8_d801, mutf8_d800, mutf8_d800, mutf8_d800,
        ))
        .unwrap();
        let diff_ldc_fffd = fingerprint_class_bytes(&build_surrogate_class(
            false, mutf8_fffd, mutf8_d800, mutf8_d800, mutf8_d800,
        ))
        .unwrap();
        assert_ne!(base.bytecode_sha256, diff_ldc_801.bytecode_sha256);
        assert_ne!(base.bytecode_sha256, diff_ldc_fffd.bytecode_sha256);
        assert_ne!(diff_ldc_801.bytecode_sha256, diff_ldc_fffd.bytecode_sha256);
        let d_ldc = compare_class_fingerprints("Surrogate.class", "java", &diff_ldc_801, &base).unwrap();
        assert_eq!(d_ldc.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);

        // 2. ConstantValue "\uD800" vs "\uD801"
        let diff_const = fingerprint_class_bytes(&build_surrogate_class(
            false, mutf8_d800, mutf8_d801, mutf8_d800, mutf8_d800,
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, diff_const.abi_sha256);
        let d_const = compare_class_fingerprints("Surrogate.class", "java", &diff_const, &base).unwrap();
        assert_eq!(d_const.kind, IcDiscrepancyKind::ConstantValueDrift);

        // 3. Annotation string "\uD800" vs "\uD801"
        let diff_anno = fingerprint_class_bytes(&build_surrogate_class(
            false, mutf8_d800, mutf8_d800, mutf8_d801, mutf8_d800,
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, diff_anno.abi_sha256);
        let d_anno = compare_class_fingerprints("Surrogate.class", "java", &diff_anno, &base).unwrap();
        assert_eq!(d_anno.kind, IcDiscrepancyKind::AbiMismatch);

        // 4. @kotlin.Metadata d1 "\uD800" vs "\uD801"
        let diff_km = fingerprint_class_bytes(&build_surrogate_class(
            false, mutf8_d800, mutf8_d800, mutf8_d800, mutf8_d801,
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, diff_km.abi_sha256);
        assert_ne!(base.kotlin_metadata_sha256, diff_km.kotlin_metadata_sha256);
        let d_km = compare_class_fingerprints("Surrogate.class", "kotlin", &diff_km, &base).unwrap();
        assert_eq!(d_km.kind, IcDiscrepancyKind::KotlinMetadataDrift);
    }

    #[test]
    fn i_stat_07_ldc_widening_canonicalizes_branches_switches_exceptions_and_stack_maps() {
        #[derive(Clone, Copy)]
        enum Mutation {
            None,
            ShiftBranchTarget,
            ShiftSwitchTarget,
            ShiftExceptionHandler,
            ShiftUninitializedOffset,
        }

        let build_widening_class = |pad_over_255: bool, mutation: Mutation| -> Vec<u8> {
            let mut b = TestClassBuilder::new();
            let u_this = b.add_utf8("com/acme/WidenTest");
            let u_sup = b.add_utf8("java/lang/Object");
            let u_code = b.add_utf8("Code");
            let u_smt = b.add_utf8("StackMapTable");
            let u_mn = b.add_utf8("eval");
            let u_md = b.add_utf8("(I)V");
            let u_ex = b.add_utf8("java/lang/RuntimeException");
            let cls_ex = b.add_class(u_ex);

            b.this_class_idx = b.add_class(u_this);
            b.super_class_idx = b.add_class(u_sup);

            if pad_over_255 {
                for i in 0..270 {
                    let _ = b.add_utf8(&format!("com/acme/Pad{i}"));
                }
            }
            let u_lit = b.add_utf8("hello-widen");
            let s_lit = b.add_string(u_lit);

            // Build instruction stream tracking exact BCIs of key labels:
            let mut code = Vec::new();
            // [0] iload_1
            code.push(0x1b);
            // [1] ifeq -> target `pc_new` (patched below)
            let pc_ifeq = code.len();
            code.extend_from_slice(&[0x99, 0x00, 0x00]);
            // [2] ldc or ldc_w (2 bytes vs 3 bytes -> shifts everything after!)
            if s_lit <= 255 {
                code.push(0x12);
                code.push(s_lit as u8);
            } else {
                code.push(0x13);
                code.extend_from_slice(&s_lit.to_be_bytes());
            }
            // [3] pop
            code.push(0x57);
            // [4] goto -> `pc_after_nops` (patched below)
            let pc_goto = code.len();
            code.extend_from_slice(&[0xa7, 0x00, 0x00]);

            // [5] `pc_new`: `new` RuntimeException (3 bytes) + `pop` (1 byte)
            let pc_new = code.len();
            code.push(0xbb);
            code.extend_from_slice(&cls_ex.to_be_bytes());
            let pc_after_new = code.len();
            code.push(0x57);

            // Insert enough `nop`s so delta from `pc_new` to `pc_after_nops` is 63 when `ldc`
            // is 2B (or 64 when `ldc_w` is 3B -> forces same_frame 63 -> same_frame_extended 251!).
            // Wait: `ldc` is BEFORE `pc_new`, so put `ldc` BETWEEN `pc_new` and `pc_after_nops` too:
            if s_lit <= 255 {
                code.push(0x12);
                code.push(s_lit as u8);
            } else {
                code.push(0x13);
                code.extend_from_slice(&s_lit.to_be_bytes());
            }
            code.push(0x57); // pop
            // Between `pc_new` and `pc_after_nops` we have: new(3) + pop(1) + ldc(2|3) + pop(1) + nops(57)
            // = 64 bytes (delta = 64 - 1 = 63) for ldc, 65 bytes (delta = 64) for ldc_w!
            for _ in 0..57 {
                code.push(0x00);
            }

            let pc_after_nops = code.len();
            // `iload_1` + `tableswitch` (alignment padding shifts due to earlier ldc_w!)
            code.push(0x1b);
            let pc_tsw = code.len();
            code.push(0xaa);
            let pad_tsw = (4 - ((pc_tsw + 1) % 4)) % 4;
            code.extend(std::iter::repeat_n(0u8, pad_tsw));
            let tsw_header = code.len();
            code.extend_from_slice(&[0u8; 4]); // default
            code.extend_from_slice(&0i32.to_be_bytes()); // low = 0
            code.extend_from_slice(&0i32.to_be_bytes()); // high = 0
            code.extend_from_slice(&[0u8; 4]); // target[0]

            let pc_tsw_case0 = code.len();
            code.push(0x00); // nop
            let pc_tsw_default = code.len();
            code.push(0x1b); // iload_1

            // `lookupswitch` (alignment padding also shifts!)
            let pc_lsw = code.len();
            code.push(0xab);
            let pad_lsw = (4 - ((pc_lsw + 1) % 4)) % 4;
            code.extend(std::iter::repeat_n(0u8, pad_lsw));
            let lsw_header = code.len();
            code.extend_from_slice(&[0u8; 4]); // default
            code.extend_from_slice(&1i32.to_be_bytes()); // npairs = 1
            code.extend_from_slice(&7i32.to_be_bytes()); // key = 7
            code.extend_from_slice(&[0u8; 4]); // target[7]

            let pc_lsw_match = code.len();
            code.push(0xb1); // return

            let pc_handler = code.len();
            code.push(0x57); // pop caught exception
            let pc_end = code.len();
            code.push(0xb1); // return

            // Patch relative offsets:
            let ifeq_target = match mutation {
                Mutation::ShiftBranchTarget => pc_after_new,
                _ => pc_new,
            };
            let ifeq_off = (ifeq_target as isize - pc_ifeq as isize) as i16;
            code[pc_ifeq + 1..pc_ifeq + 3].copy_from_slice(&ifeq_off.to_be_bytes());

            let goto_off = (pc_after_nops as isize - pc_goto as isize) as i16;
            code[pc_goto + 1..pc_goto + 3].copy_from_slice(&goto_off.to_be_bytes());

            let tsw_def_off = (pc_tsw_default as isize - pc_tsw as isize) as i32;
            let tsw_c0_target = match mutation {
                Mutation::ShiftSwitchTarget => pc_tsw_default,
                _ => pc_tsw_case0,
            };
            let tsw_c0_off = (tsw_c0_target as isize - pc_tsw as isize) as i32;
            code[tsw_header..tsw_header + 4].copy_from_slice(&tsw_def_off.to_be_bytes());
            code[tsw_header + 12..tsw_header + 16].copy_from_slice(&tsw_c0_off.to_be_bytes());

            let lsw_def_off = (pc_handler as isize - pc_lsw as isize) as i32;
            let lsw_m_off = (pc_lsw_match as isize - pc_lsw as isize) as i32;
            code[lsw_header..lsw_header + 4].copy_from_slice(&lsw_def_off.to_be_bytes());
            code[lsw_header + 12..lsw_header + 16].copy_from_slice(&lsw_m_off.to_be_bytes());

            // Exception table (both end_pc < code.len() and end_pc == code.len()):
            let ex_handler_pc = match mutation {
                Mutation::ShiftExceptionHandler => pc_end,
                _ => pc_handler,
            };
            let exceptions = [
                (pc_new as u16, pc_lsw_match as u16, ex_handler_pc as u16, cls_ex),
                (pc_handler as u16, code.len() as u16, ex_handler_pc as u16, 0u16),
            ];

            // StackMapTable:
            // Frame 0 at `pc_new` (full_frame with ITEM_Uninitialized pointing to `pc_new`):
            let uninit_off = match mutation {
                Mutation::ShiftUninitializedOffset => pc_after_new as u16,
                _ => pc_new as u16,
            };
            // Frame 1 at `pc_after_nops`: delta crosses 63 -> 64 (`same_frame` -> `same_frame_extended`)!
            let delta1 = (pc_after_nops - pc_new - 1) as u16;
            // Frame 2 at `pc_handler`: `same_locals_1_stack_item`
            let delta2 = (pc_handler - pc_after_nops - 1) as u16;

            let mut smt = Vec::new();
            smt.extend_from_slice(&3u16.to_be_bytes()); // num_entries
            // Entry 0: full_frame (255) at pc_new
            smt.push(255u8);
            smt.extend_from_slice(&(pc_new as u16).to_be_bytes());
            smt.extend_from_slice(&1u16.to_be_bytes()); // 1 local
            smt.push(8u8); // ITEM_Uninitialized
            smt.extend_from_slice(&uninit_off.to_be_bytes());
            smt.extend_from_slice(&0u16.to_be_bytes()); // 0 stack
            // Entry 1: same_frame (0..=63) or same_frame_extended (251)
            if delta1 <= 63 {
                smt.push(delta1 as u8);
            } else {
                smt.push(251u8);
                smt.extend_from_slice(&delta1.to_be_bytes());
            }
            // Entry 2: same_locals_1_stack_item (64..=127) or extended (247)
            if delta2 <= 63 {
                smt.push(64 + delta2 as u8);
            } else {
                smt.push(247u8);
                smt.extend_from_slice(&delta2.to_be_bytes());
            }
            smt.push(7u8); // ITEM_Object
            smt.extend_from_slice(&cls_ex.to_be_bytes());

            let mut code_payload = Vec::new();
            code_payload.extend_from_slice(&3u16.to_be_bytes()); // max_stack
            code_payload.extend_from_slice(&2u16.to_be_bytes()); // max_locals
            code_payload.extend_from_slice(&(code.len() as u32).to_be_bytes());
            code_payload.extend_from_slice(&code);
            code_payload.extend_from_slice(&(exceptions.len() as u16).to_be_bytes());
            for (s, e, h, c) in exceptions {
                code_payload.extend_from_slice(&s.to_be_bytes());
                code_payload.extend_from_slice(&e.to_be_bytes());
                code_payload.extend_from_slice(&h.to_be_bytes());
                code_payload.extend_from_slice(&c.to_be_bytes());
            }
            code_payload.extend_from_slice(&1u16.to_be_bytes());
            code_payload.extend_from_slice(&u_smt.to_be_bytes());
            code_payload.extend_from_slice(&(smt.len() as u32).to_be_bytes());
            code_payload.extend_from_slice(&smt);

            b.methods.push(TestMethod {
                access_flags: 0x0009,
                name_idx: u_mn,
                desc_idx: u_md,
                attrs: vec![(u_code, code_payload)],
            });
            b.build()
        };

        let clean = build_widening_class(false, Mutation::None);
        let widened = build_widening_class(true, Mutation::None);
        let clean_fp = fingerprint_class_bytes(&clean).unwrap();
        let widened_fp = fingerprint_class_bytes(&widened).unwrap();
        assert_ne!(clean_fp.raw_sha256, widened_fp.raw_sha256);
        assert_eq!(clean_fp.abi_sha256, widened_fp.abi_sha256);
        assert_eq!(
            clean_fp.bytecode_sha256, widened_fp.bytecode_sha256,
            "ldc -> ldc_w widening must produce identical canonical bytecode fingerprint"
        );
        assert!(compare_class_fingerprints("WidenTest.class", "java", &widened_fp, &clean_fp).is_none());

        for (label, mut_kind) in [
            ("branch target", Mutation::ShiftBranchTarget),
            ("switch target", Mutation::ShiftSwitchTarget),
            ("exception handler", Mutation::ShiftExceptionHandler),
            ("ITEM_Uninitialized offset", Mutation::ShiftUninitializedOffset),
        ] {
            let mutated_fp =
                fingerprint_class_bytes(&build_widening_class(false, mut_kind)).unwrap();
            let diff =
                compare_class_fingerprints("WidenTest.class", "java", &mutated_fp, &clean_fp)
                    .unwrap_or_else(|| panic!("expected InlineOrBytecodeDrift for {label}"));
            assert_eq!(diff.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);
        }
    }

    #[test]
    fn i_stat_08_resolves_nested_dynamic_constants_with_memo_cycle_and_depth_guard() {
        let encode_bsm_attr = |bsms: &[(u16, Vec<u16>)]| -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&(bsms.len() as u16).to_be_bytes());
            for (mh, args) in bsms {
                p.extend_from_slice(&mh.to_be_bytes());
                p.extend_from_slice(&(args.len() as u16).to_be_bytes());
                for a in args {
                    p.extend_from_slice(&a.to_be_bytes());
                }
            }
            p
        };

        let build_nested_condy_class = |reorder_bsms: bool, inner_arg: &str| -> Vec<u8> {
            let mut b = TestClassBuilder::new();
            let u_this = b.add_utf8("com/acme/Condy");
            let u_sup = b.add_utf8("java/lang/Object");
            let u_code = b.add_utf8("Code");
            let u_bsm_attr = b.add_utf8("BootstrapMethods");
            let u_mn = b.add_utf8("call");
            let u_md = b.add_utf8("()Ljava/lang/Object;");

            let u_bsm_cls = b.add_utf8("com/acme/Bsm");
            let cls_bsm = b.add_class(u_bsm_cls);
            let u_bsm_m = b.add_utf8("boot");
            let u_bsm_d = b.add_utf8("(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/Object;)Ljava/lang/Object;");
            let nat_bsm = b.add_name_and_type(u_bsm_m, u_bsm_d);
            let mref_bsm = b.add_methodref(cls_bsm, nat_bsm);
            let mh_bsm = b.add_method_handle(6, mref_bsm); // REF_invokeStatic

            let u_dyn_name = b.add_utf8("constVal");
            let u_dyn_desc = b.add_utf8("Ljava/lang/String;");
            let nat_dyn = b.add_name_and_type(u_dyn_name, u_dyn_desc);

            let u_indy_name = b.add_utf8("make");
            let u_indy_desc = b.add_utf8("()Ljava/lang/Object;");
            let nat_indy = b.add_name_and_type(u_indy_name, u_indy_desc);

            let u_inner = b.add_utf8(inner_arg);
            let s_inner = b.add_string(u_inner);

            b.this_class_idx = b.add_class(u_this);
            b.super_class_idx = b.add_class(u_sup);

            let (bsms, outer_bsm_idx) = if !reorder_bsms {
                let dyn_cp = b.add_dynamic(0, nat_dyn);
                (
                    vec![(mh_bsm, vec![s_inner]), (mh_bsm, vec![dyn_cp])],
                    1u16,
                )
            } else {
                // Shift BSM indices by prepending an unused dummy BSM at #0!
                let u_dummy = b.add_utf8("unused");
                let s_dummy = b.add_string(u_dummy);
                let dyn_cp = b.add_dynamic(1, nat_dyn);
                (
                    vec![
                        (mh_bsm, vec![s_dummy]),
                        (mh_bsm, vec![s_inner]),
                        (mh_bsm, vec![dyn_cp]),
                    ],
                    2u16,
                )
            };

            let indy_cp = b.add_invoke_dynamic(outer_bsm_idx, nat_indy);
            let code = [0xba, (indy_cp >> 8) as u8, indy_cp as u8, 0, 0, 0xb0]; // invokedynamic, areturn

            b.methods.push(TestMethod {
                access_flags: 0x0009,
                name_idx: u_mn,
                desc_idx: u_md,
                attrs: vec![(u_code, encode_code_attr(2, 1, &code, None))],
            });
            b.class_attrs.push((u_bsm_attr, encode_bsm_attr(&bsms)));
            b.build()
        };

        let base = fingerprint_class_bytes(&build_nested_condy_class(false, "v1")).unwrap();
        let reordered = fingerprint_class_bytes(&build_nested_condy_class(true, "v1")).unwrap();
        assert_eq!(base.bytecode_sha256, reordered.bytecode_sha256);
        assert!(compare_class_fingerprints("Condy.class", "java", &reordered, &base).is_none());

        let changed_inner = fingerprint_class_bytes(&build_nested_condy_class(false, "v2")).unwrap();
        assert_ne!(base.bytecode_sha256, changed_inner.bytecode_sha256);
        let diff = compare_class_fingerprints("Condy.class", "java", &changed_inner, &base).unwrap();
        assert_eq!(diff.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);

        // Diamond DAG sharing across 20 levels (2^20 paths without memoization) finishes immediately.
        let mut dag_b = TestClassBuilder::new();
        let u_this = dag_b.add_utf8("com/acme/Dag");
        let u_sup = dag_b.add_utf8("java/lang/Object");
        let u_code = dag_b.add_utf8("Code");
        let u_bsm_attr = dag_b.add_utf8("BootstrapMethods");
        let u_mn = dag_b.add_utf8("dag");
        let u_md = dag_b.add_utf8("()Ljava/lang/Object;");
        let u_bsm_cls = dag_b.add_utf8("com/acme/Bsm");
        let cls_bsm = dag_b.add_class(u_bsm_cls);
        let u_bsm_m = dag_b.add_utf8("combine");
        let u_bsm_d = dag_b.add_utf8("()Ljava/lang/Object;");
        let nat_bsm = dag_b.add_name_and_type(u_bsm_m, u_bsm_d);
        let mref_bsm = dag_b.add_methodref(cls_bsm, nat_bsm);
        let mh_bsm = dag_b.add_method_handle(6, mref_bsm);
        let nat_dyn = dag_b.add_name_and_type(u_mn, u_md);
        dag_b.this_class_idx = dag_b.add_class(u_this);
        dag_b.super_class_idx = dag_b.add_class(u_sup);

        let mut dag_bsms = vec![(mh_bsm, vec![dag_b.add_int(1)])];
        for level in 0..10u16 {
            let prev_dyn = dag_b.add_dynamic(level, nat_dyn);
            dag_bsms.push((mh_bsm, vec![prev_dyn, prev_dyn]));
        }
        let top_dyn = dag_b.add_dynamic(10, nat_dyn);
        let dag_code = [0x13, (top_dyn >> 8) as u8, top_dyn as u8, 0xb0];
        dag_b.methods.push(TestMethod {
            access_flags: 0x0009,
            name_idx: u_mn,
            desc_idx: u_md,
            attrs: vec![(u_code, encode_code_attr(2, 1, &dag_code, None))],
        });
        dag_b.class_attrs.push((u_bsm_attr, encode_bsm_attr(&dag_bsms)));
        assert!(fingerprint_class_bytes(&dag_b.build()).is_ok());

        // Cycle in BootstrapMethods (BSM 0 -> Dynamic(bsm=1) -> BSM 1 -> Dynamic(bsm=0)) -> Err.
        let mut cyc_b = TestClassBuilder::new();
        let u_this = cyc_b.add_utf8("com/acme/Cycle");
        let u_sup = cyc_b.add_utf8("java/lang/Object");
        let u_bsm_attr = cyc_b.add_utf8("BootstrapMethods");
        let u_bsm_cls = cyc_b.add_utf8("com/acme/Bsm");
        let cls_bsm = cyc_b.add_class(u_bsm_cls);
        let u_bsm_m = dag_b.add_utf8("boot"); // unused
        let _ = u_bsm_m;
        let u_m = cyc_b.add_utf8("boot");
        let u_d = cyc_b.add_utf8("()Ljava/lang/Object;");
        let nat = cyc_b.add_name_and_type(u_m, u_d);
        let mref = cyc_b.add_methodref(cls_bsm, nat);
        let mh = cyc_b.add_method_handle(6, mref);
        let d0 = cyc_b.add_dynamic(0, nat);
        let d1 = cyc_b.add_dynamic(1, nat);
        cyc_b.this_class_idx = cyc_b.add_class(u_this);
        cyc_b.super_class_idx = cyc_b.add_class(u_sup);
        cyc_b
            .class_attrs
            .push((u_bsm_attr, encode_bsm_attr(&[(mh, vec![d1]), (mh, vec![d0])])));
        let cyc_err = fingerprint_class_bytes(&cyc_b.build()).unwrap_err();
        assert!(cyc_err.to_string().contains("cyclic BootstrapMethods"), "{cyc_err}");

        // Excessive recursion depth -> Err.
        let mut deep_b = TestClassBuilder::new();
        let u_this = deep_b.add_utf8("com/acme/Deep");
        let u_sup = deep_b.add_utf8("java/lang/Object");
        let u_bsm_attr = deep_b.add_utf8("BootstrapMethods");
        let u_m = deep_b.add_utf8("boot");
        let u_d = deep_b.add_utf8("()Ljava/lang/Object;");
        let cls = deep_b.add_class(u_this);
        let nat = deep_b.add_name_and_type(u_m, u_d);
        let mref = deep_b.add_methodref(cls, nat);
        let mh = deep_b.add_method_handle(6, mref);
        deep_b.this_class_idx = cls;
        deep_b.super_class_idx = deep_b.add_class(u_sup);
        let mut deep_bsms = vec![(mh, vec![deep_b.add_int(0)])];
        for level in 0..(MAX_CP_RESOLVE_DEPTH as u16 + 2) {
            let prev = deep_b.add_dynamic(level, nat);
            deep_bsms.push((mh, vec![prev]));
        }
        deep_b
            .class_attrs
            .push((u_bsm_attr, encode_bsm_attr(&deep_bsms)));
        let deep_err = fingerprint_class_bytes(&deep_b.build()).unwrap_err();
        assert!(deep_err.to_string().contains("max depth"), "{deep_err}");
    }

    #[test]
    fn i_stat_12_parses_and_hashes_method_parameters_in_declaration_order() {
        let build_with_params =
            |reorder_cp: bool, params: &[(Option<&str>, u16)]| -> Vec<u8> {
                let mut b = TestClassBuilder::new();
                if reorder_cp {
                    let _ = b.add_utf8("com/acme/CpPadding");
                }
                let u_this = b.add_utf8("com/acme/Params");
                let u_sup = b.add_utf8("java/lang/Object");
                let u_mp = b.add_utf8("MethodParameters");
                let u_mn = b.add_utf8("compute");
                let u_md = b.add_utf8("(II)I");
                b.this_class_idx = b.add_class(u_this);
                b.super_class_idx = b.add_class(u_sup);

                let mut payload = vec![params.len() as u8];
                for (name_opt, flags) in params {
                    let name_idx = match name_opt {
                        Some(n) => b.add_utf8(n),
                        None => 0,
                    };
                    payload.extend_from_slice(&name_idx.to_be_bytes());
                    payload.extend_from_slice(&flags.to_be_bytes());
                }

                b.methods.push(TestMethod {
                    access_flags: 0x0001,
                    name_idx: u_mn,
                    desc_idx: u_md,
                    attrs: vec![(u_mp, payload)],
                });
                b.build()
            };

        let base = fingerprint_class_bytes(&build_with_params(
            false,
            &[(Some("alpha"), 0x0010), (None, 0x1000)],
        ))
        .unwrap();
        assert_eq!(
            base.methods[0].parameters,
            vec![
                CanonicalMethodParameter {
                    name: Some("alpha".to_string()),
                    access_flags: 0x0010,
                },
                CanonicalMethodParameter {
                    name: None,
                    access_flags: 0x1000,
                },
            ]
        );

        let reordered = fingerprint_class_bytes(&build_with_params(
            true,
            &[(Some("alpha"), 0x0010), (None, 0x1000)],
        ))
        .unwrap();
        assert_eq!(base.abi_sha256, reordered.abi_sha256);
        assert!(compare_class_fingerprints("Params.class", "java", &reordered, &base).is_none());

        // Declaration order matters: swapping (alpha, None) -> (None, alpha) is an ABI change.
        let swapped = fingerprint_class_bytes(&build_with_params(
            false,
            &[(None, 0x1000), (Some("alpha"), 0x0010)],
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, swapped.abi_sha256);
        let diff_swap = compare_class_fingerprints("Params.class", "java", &swapped, &base).unwrap();
        assert_eq!(diff_swap.kind, IcDiscrepancyKind::AbiMismatch);
        assert!(diff_swap
            .details
            .iter()
            .any(|d| d.contains("MethodParameters differ")));

        // Changing parameter name or access flags is detected.
        let renamed = fingerprint_class_bytes(&build_with_params(
            false,
            &[(Some("beta"), 0x0010), (None, 0x1000)],
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, renamed.abi_sha256);

        let reflagged = fingerprint_class_bytes(&build_with_params(
            false,
            &[(Some("alpha"), 0x8010), (None, 0x1000)],
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, reflagged.abi_sha256);
    }

    #[test]
    fn j_stat_04_enclosing_method_resolved_symbolically_in_fingerprint_and_diff() {
        let build_with_enclosing =
            |reorder_cp: bool, enc: Option<(&str, Option<(&str, &str)>)>| -> Vec<u8> {
                let mut b = TestClassBuilder::new();
                if reorder_cp {
                    let _ = b.add_utf8("com/acme/CpPadding");
                }
                let u_this = b.add_utf8("com/acme/Outer$1Local");
                let u_sup = b.add_utf8("java/lang/Object");
                b.this_class_idx = b.add_class(u_this);
                b.super_class_idx = b.add_class(u_sup);

                if let Some((enc_cls, enc_method)) = enc {
                    let u_attr = b.add_utf8("EnclosingMethod");
                    let u_enc_cls = b.add_utf8(enc_cls);
                    let cls_idx = b.add_class(u_enc_cls);
                    let method_idx = match enc_method {
                        Some((m_name, m_desc)) => {
                            let u_mn = b.add_utf8(m_name);
                            let u_md = b.add_utf8(m_desc);
                            b.add_name_and_type(u_mn, u_md)
                        }
                        None => 0,
                    };
                    let mut payload = Vec::with_capacity(4);
                    payload.extend_from_slice(&cls_idx.to_be_bytes());
                    payload.extend_from_slice(&method_idx.to_be_bytes());
                    b.class_attrs.push((u_attr, payload));
                }
                b.build()
            };

        let base = fingerprint_class_bytes(&build_with_enclosing(
            false,
            Some(("com/acme/Outer", Some(("compute", "(I)V")))),
        ))
        .unwrap();
        assert_eq!(
            base.enclosing_method,
            Some((
                "com/acme/Outer".to_string(),
                Some(("compute".to_string(), "(I)V".to_string()))
            ))
        );

        // Reordered CP indices for identical EnclosingMethod produce the exact same ABI hash.
        let reordered = fingerprint_class_bytes(&build_with_enclosing(
            true,
            Some(("com/acme/Outer", Some(("compute", "(I)V")))),
        ))
        .unwrap();
        assert_ne!(base.raw_sha256, reordered.raw_sha256);
        assert_eq!(base.abi_sha256, reordered.abi_sha256);
        assert!(compare_class_fingerprints("Outer$1Local.class", "java", &reordered, &base).is_none());

        // Different enclosing method name/descriptor -> AbiMismatch with EnclosingMethod detail.
        let diff_method = fingerprint_class_bytes(&build_with_enclosing(
            false,
            Some(("com/acme/Outer", Some(("other", "(I)V")))),
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, diff_method.abi_sha256);
        let d_m =
            compare_class_fingerprints("Outer$1Local.class", "java", &diff_method, &base).unwrap();
        assert_eq!(d_m.kind, IcDiscrepancyKind::AbiMismatch);
        assert!(d_m.details.iter().any(|d| d.contains("EnclosingMethod")));

        // Class-only EnclosingMethod (method_index == 0) vs method-enclosed -> AbiMismatch.
        let class_only =
            fingerprint_class_bytes(&build_with_enclosing(false, Some(("com/acme/Outer", None))))
                .unwrap();
        assert_eq!(
            class_only.enclosing_method,
            Some(("com/acme/Outer".to_string(), None))
        );
        assert_ne!(base.abi_sha256, class_only.abi_sha256);
        let d_c =
            compare_class_fingerprints("Outer$1Local.class", "java", &class_only, &base).unwrap();
        assert_eq!(d_c.kind, IcDiscrepancyKind::AbiMismatch);
        assert!(d_c.details.iter().any(|d| d.contains("EnclosingMethod")));

        // Different enclosing class -> AbiMismatch.
        let diff_cls =
            fingerprint_class_bytes(&build_with_enclosing(false, Some(("com/acme/Other", None))))
                .unwrap();
        assert_ne!(class_only.abi_sha256, diff_cls.abi_sha256);

        // Absent vs present EnclosingMethod -> AbiMismatch.
        let absent = fingerprint_class_bytes(&build_with_enclosing(false, None)).unwrap();
        assert_eq!(absent.enclosing_method, None);
        assert_ne!(base.abi_sha256, absent.abi_sha256);
        let d_abs =
            compare_class_fingerprints("Outer$1Local.class", "java", &absent, &base).unwrap();
        assert_eq!(d_abs.kind, IcDiscrepancyKind::AbiMismatch);
        assert!(d_abs.details.iter().any(|d| d.contains("EnclosingMethod")));

        // Malformed EnclosingMethod length -> Err.
        let mut bad = TestClassBuilder::new();
        let u_this = bad.add_utf8("com/acme/Bad");
        let u_sup = bad.add_utf8("java/lang/Object");
        let u_attr = bad.add_utf8("EnclosingMethod");
        bad.this_class_idx = bad.add_class(u_this);
        bad.super_class_idx = bad.add_class(u_sup);
        bad.class_attrs.push((u_attr, vec![0, 1]));
        assert!(fingerprint_class_bytes(&bad.build()).is_err());
    }

    #[test]
    fn j_stat_05_module_provides_preserves_with_classes_declaration_order() {
        let build_module_provides =
            |reorder_cp: bool, directives: &[(&str, &[&str])]| -> Vec<u8> {
                let mut b = TestClassBuilder::new();
                if reorder_cp {
                    let _ = b.add_utf8("com/acme/CpPadding");
                }
                b.access_flags = 0x8000; // ACC_MODULE
                let u_this = b.add_utf8("module-info");
                let u_mod_attr = b.add_utf8("Module");
                let u_self_mod = b.add_utf8("com.acme.mod");
                b.this_class_idx = b.add_class(u_this);
                b.super_class_idx = 0;
                let m_self = b.add_module(u_self_mod);

                let mut mod_payload = Vec::new();
                mod_payload.extend_from_slice(&m_self.to_be_bytes());
                mod_payload.extend_from_slice(&0u16.to_be_bytes()); // module_flags
                mod_payload.extend_from_slice(&0u16.to_be_bytes()); // module_version_index
                mod_payload.extend_from_slice(&0u16.to_be_bytes()); // requires_count
                mod_payload.extend_from_slice(&0u16.to_be_bytes()); // exports_count
                mod_payload.extend_from_slice(&0u16.to_be_bytes()); // opens_count
                mod_payload.extend_from_slice(&0u16.to_be_bytes()); // uses_count
                mod_payload.extend_from_slice(&(directives.len() as u16).to_be_bytes());
                for (svc, withs) in directives {
                    let u_svc = b.add_utf8(svc);
                    let c_svc = b.add_class(u_svc);
                    mod_payload.extend_from_slice(&c_svc.to_be_bytes());
                    mod_payload.extend_from_slice(&(withs.len() as u16).to_be_bytes());
                    for w in *withs {
                        let u_w = b.add_utf8(w);
                        let c_w = b.add_class(u_w);
                        mod_payload.extend_from_slice(&c_w.to_be_bytes());
                    }
                }
                b.class_attrs.push((u_mod_attr, mod_payload));
                b.build()
            };

        let base = fingerprint_class_bytes(&build_module_provides(
            false,
            &[
                ("com/acme/SvcA", &["com/acme/ZImpl", "com/acme/AImpl"]),
                ("com/acme/SvcB", &["com/acme/BImpl"]),
            ],
        ))
        .unwrap();

        // Reordering independent `provides` directives + shifting CP indices preserves ABI hash.
        let reordered_directives = fingerprint_class_bytes(&build_module_provides(
            true,
            &[
                ("com/acme/SvcB", &["com/acme/BImpl"]),
                ("com/acme/SvcA", &["com/acme/ZImpl", "com/acme/AImpl"]),
            ],
        ))
        .unwrap();
        assert_eq!(base.abi_sha256, reordered_directives.abi_sha256);
        assert!(
            compare_class_fingerprints("module-info.class", "java", &reordered_directives, &base)
                .is_none()
        );

        // Reordering `with` implementation classes within a single `provides` directive MUST diverge.
        let swapped_with = fingerprint_class_bytes(&build_module_provides(
            false,
            &[
                ("com/acme/SvcA", &["com/acme/AImpl", "com/acme/ZImpl"]),
                ("com/acme/SvcB", &["com/acme/BImpl"]),
            ],
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, swapped_with.abi_sha256);
        let diff = compare_class_fingerprints("module-info.class", "java", &swapped_with, &base)
            .expect("expected AbiMismatch when provides with_classes order differs");
        assert_eq!(diff.kind, IcDiscrepancyKind::AbiMismatch);
    }

    #[test]
    fn k_stat_04_exceptions_preserve_declaration_order_and_throws_target_binding() {
        let build_throws_class =
            |reorder_cp: bool, exceptions: &[&str], throws_idx: u16, invisible: bool| -> Vec<u8> {
                let mut b = TestClassBuilder::new();
                if reorder_cp {
                    let _ = b.add_utf8("com/acme/ThrowsPadding");
                }
                let u_this = b.add_utf8("com/acme/Thrower");
                let u_sup = b.add_utf8("java/lang/Object");
                let u_ex_attr = b.add_utf8("Exceptions");
                let u_tann_attr = b.add_utf8(if invisible {
                    "RuntimeInvisibleTypeAnnotations"
                } else {
                    "RuntimeVisibleTypeAnnotations"
                });
                let u_mn = b.add_utf8("check");
                let u_md = b.add_utf8("()V");
                let u_ann = b.add_utf8("Lcom/acme/Checked;");
                b.this_class_idx = b.add_class(u_this);
                b.super_class_idx = b.add_class(u_sup);

                let mut ex_payload = Vec::new();
                ex_payload.extend_from_slice(&(exceptions.len() as u16).to_be_bytes());
                for ex in exceptions {
                    let u_ex = b.add_utf8(ex);
                    let c_ex = b.add_class(u_ex);
                    ex_payload.extend_from_slice(&c_ex.to_be_bytes());
                }

                let mut ta_payload = Vec::new();
                ta_payload.extend_from_slice(&1u16.to_be_bytes()); // num_annotations = 1
                ta_payload.push(0x17); // target_type = throws_target
                ta_payload.extend_from_slice(&throws_idx.to_be_bytes());
                ta_payload.push(0); // type_path.path_length = 0
                ta_payload.extend_from_slice(&u_ann.to_be_bytes());
                ta_payload.extend_from_slice(&0u16.to_be_bytes()); // 0 element_value_pairs

                b.methods.push(TestMethod {
                    access_flags: 0x0001,
                    name_idx: u_mn,
                    desc_idx: u_md,
                    attrs: vec![(u_ex_attr, ex_payload), (u_tann_attr, ta_payload)],
                });
                b.build()
            };

        let base = fingerprint_class_bytes(&build_throws_class(
            false,
            &["java/io/IOException", "java/sql/SQLException"],
            0,
            false,
        ))
        .unwrap();
        assert_eq!(
            base.methods[0].exceptions,
            vec![
                "java/io/IOException".to_string(),
                "java/sql/SQLException".to_string(),
            ]
        );

        let reordered_cp = fingerprint_class_bytes(&build_throws_class(
            true,
            &["java/io/IOException", "java/sql/SQLException"],
            0,
            false,
        ))
        .unwrap();
        assert_eq!(base.abi_sha256, reordered_cp.abi_sha256);
        assert!(compare_class_fingerprints("Thrower.class", "java", &reordered_cp, &base).is_none());

        // `throws @Checked IOException, SQLException` vs `throws @Checked SQLException, IOException`
        let swapped = fingerprint_class_bytes(&build_throws_class(
            false,
            &["java/sql/SQLException", "java/io/IOException"],
            0,
            false,
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, swapped.abi_sha256);
        let diff_swapped =
            compare_class_fingerprints("Thrower.class", "java", &swapped, &base).unwrap();
        assert_eq!(diff_swapped.kind, IcDiscrepancyKind::AbiMismatch);

        // `throws @Checked SQLException, IOException` vs `throws SQLException, @Checked IOException`
        let shifted_idx = fingerprint_class_bytes(&build_throws_class(
            false,
            &["java/sql/SQLException", "java/io/IOException"],
            1,
            false,
        ))
        .unwrap();
        assert_ne!(swapped.abi_sha256, shifted_idx.abi_sha256);
        let diff_shifted =
            compare_class_fingerprints("Thrower.class", "java", &shifted_idx, &swapped).unwrap();
        assert_eq!(diff_shifted.kind, IcDiscrepancyKind::AbiMismatch);

        // Visible vs invisible throws type annotation also diverges.
        let invisible = fingerprint_class_bytes(&build_throws_class(
            false,
            &["java/io/IOException", "java/sql/SQLException"],
            0,
            true,
        ))
        .unwrap();
        assert_ne!(base.abi_sha256, invisible.abi_sha256);
    }

    #[test]
    fn k_stat_05_code_type_annotations_canonicalize_cp_and_bci_offsets() {
        #[derive(Clone, Copy)]
        enum CodeTannMut {
            None,
            ChangeRvtaValue,
            ChangeRitaValue,
            MoveVisibleToInvisible,
            ShiftLocalVarLength,
            ShiftLocalVarSlot,
            ShiftOffsetTarget,
            ShiftTypeArgIndex,
            DropCodeTypeAnns,
        }

        let build_code_tann_class =
            |pad_over_255: bool, reverse_rvta_order: bool, mut_kind: CodeTannMut| -> Vec<u8> {
                let mut b = TestClassBuilder::new();
                let u_this = b.add_utf8("com/acme/CodeTann");
                let u_sup = b.add_utf8("java/lang/Object");
                let u_code = b.add_utf8("Code");
                let u_rvta = b.add_utf8("RuntimeVisibleTypeAnnotations");
                let u_rita = b.add_utf8("RuntimeInvisibleTypeAnnotations");
                let u_mn = b.add_utf8("run");
                let u_md = b.add_utf8("()V");

                let u_box = b.add_utf8("com/acme/Box");
                let cls_box = b.add_class(u_box);
                let u_ex = b.add_utf8("java/lang/RuntimeException");
                let cls_ex = b.add_class(u_ex);

                let u_nn = b.add_utf8("Lcom/acme/NonNull;");
                let u_tag = b.add_utf8("Lcom/acme/TypeTag;");
                let u_cls_only = b.add_utf8("Lcom/acme/ClassOnly;");
                let u_key = b.add_utf8("value");

                if pad_over_255 {
                    for i in 0..270 {
                        let _ = b.add_utf8(&format!("com/acme/CodeTannPad{i}"));
                    }
                }

                let u_lit = b.add_utf8("hello-tann");
                let s_lit = b.add_string(u_lit);

                let rvta_val = match mut_kind {
                    CodeTannMut::ChangeRvtaValue => "lv2",
                    _ => "lv",
                };
                let rita_val = match mut_kind {
                    CodeTannMut::ChangeRitaValue => "inv2",
                    _ => "inv",
                };
                let u_lv = b.add_utf8(rvta_val);
                let u_new = b.add_utf8("new");
                let u_cast = b.add_utf8("cast");
                let u_inv = b.add_utf8(rita_val);

                b.this_class_idx = b.add_class(u_this);
                b.super_class_idx = b.add_class(u_sup);

                let mut code = Vec::new();
                // Early ldc / ldc_w shifts all subsequent BCIs by +1 byte!
                if s_lit <= 255 {
                    code.push(0x12);
                    code.push(s_lit as u8);
                } else {
                    code.push(0x13);
                    code.extend_from_slice(&s_lit.to_be_bytes());
                }
                code.push(0x57); // pop

                let pc_new = code.len();
                code.push(0xbb); // new com/acme/Box
                code.extend_from_slice(&cls_box.to_be_bytes());
                code.push(0x4c); // astore_1

                let pc_scope_start = code.len();
                code.push(0x2b); // aload_1
                // Another ldc / ldc_w INSIDE the localvar scope changes `length` too!
                if s_lit <= 255 {
                    code.push(0x12);
                    code.push(s_lit as u8);
                } else {
                    code.push(0x13);
                    code.extend_from_slice(&s_lit.to_be_bytes());
                }
                code.push(0x57); // pop
                let pc_checkcast = code.len();
                code.push(0xc0); // checkcast com/acme/Box
                code.extend_from_slice(&cls_box.to_be_bytes());
                code.push(0x57); // pop
                let pc_scope_end = code.len();
                code.push(0xb1); // return

                let pc_handler = code.len();
                code.push(0x57); // pop
                code.push(0xb1); // return

                let push_str_ann = |buf: &mut Vec<u8>, ann_idx: u16, val_idx: u16| {
                    buf.extend_from_slice(&ann_idx.to_be_bytes());
                    buf.extend_from_slice(&1u16.to_be_bytes());
                    buf.extend_from_slice(&u_key.to_be_bytes());
                    buf.push(b's');
                    buf.extend_from_slice(&val_idx.to_be_bytes());
                };

                let scope_len = match mut_kind {
                    CodeTannMut::ShiftLocalVarLength => (pc_scope_end - pc_scope_start - 1) as u16,
                    _ => (pc_scope_end - pc_scope_start) as u16,
                };
                let lv_slot: u16 = match mut_kind {
                    CodeTannMut::ShiftLocalVarSlot => 2,
                    _ => 1,
                };
                let new_off = match mut_kind {
                    CodeTannMut::ShiftOffsetTarget => pc_scope_start as u16,
                    _ => pc_new as u16,
                };
                let cast_type_arg: u8 = match mut_kind {
                    CodeTannMut::ShiftTypeArgIndex => 1,
                    _ => 0,
                };

                let mut entry_lv = Vec::new();
                entry_lv.push(0x40); // localvar_target
                entry_lv.extend_from_slice(&1u16.to_be_bytes());
                entry_lv.extend_from_slice(&(pc_scope_start as u16).to_be_bytes());
                entry_lv.extend_from_slice(&scope_len.to_be_bytes());
                entry_lv.extend_from_slice(&lv_slot.to_be_bytes());
                entry_lv.push(0); // path_length = 0
                push_str_ann(&mut entry_lv, u_nn, u_lv);

                let mut entry_new = Vec::new();
                entry_new.push(0x44); // offset_target (new)
                entry_new.extend_from_slice(&new_off.to_be_bytes());
                entry_new.push(0); // path_length = 0
                push_str_ann(&mut entry_new, u_tag, u_new);

                let mut entry_cast = Vec::new();
                entry_cast.push(0x47); // type_argument_target (cast)
                entry_cast.extend_from_slice(&(pc_checkcast as u16).to_be_bytes());
                entry_cast.push(cast_type_arg);
                entry_cast.push(1); // path_length = 1
                entry_cast.push(3); // TYPE_ARGUMENT
                entry_cast.push(0);
                push_str_ann(&mut entry_cast, u_tag, u_cast);

                let mut rvta_payload = Vec::new();
                let rvta_entries = if reverse_rvta_order {
                    vec![&entry_cast, &entry_new, &entry_lv]
                } else {
                    vec![&entry_lv, &entry_new, &entry_cast]
                };

                let mut entry_catch = Vec::new();
                entry_catch.push(0x42); // catch_target
                entry_catch.extend_from_slice(&0u16.to_be_bytes());
                entry_catch.push(0);
                push_str_ann(&mut entry_catch, u_cls_only, u_inv);

                let mut rita_payload = Vec::new();
                match mut_kind {
                    CodeTannMut::MoveVisibleToInvisible => {
                        rvta_payload.extend_from_slice(&2u16.to_be_bytes());
                        rvta_payload.extend_from_slice(&entry_new);
                        rvta_payload.extend_from_slice(&entry_cast);
                        rita_payload.extend_from_slice(&2u16.to_be_bytes());
                        rita_payload.extend_from_slice(&entry_catch);
                        rita_payload.extend_from_slice(&entry_lv);
                    }
                    _ => {
                        rvta_payload.extend_from_slice(&(rvta_entries.len() as u16).to_be_bytes());
                        for e in rvta_entries {
                            rvta_payload.extend_from_slice(e);
                        }
                        rita_payload.extend_from_slice(&1u16.to_be_bytes());
                        rita_payload.extend_from_slice(&entry_catch);
                    }
                }

                let mut code_payload = Vec::new();
                code_payload.extend_from_slice(&3u16.to_be_bytes());
                code_payload.extend_from_slice(&3u16.to_be_bytes());
                code_payload.extend_from_slice(&(code.len() as u32).to_be_bytes());
                code_payload.extend_from_slice(&code);
                code_payload.extend_from_slice(&1u16.to_be_bytes()); // 1 exception handler
                code_payload.extend_from_slice(&(pc_scope_start as u16).to_be_bytes());
                code_payload.extend_from_slice(&(pc_scope_end as u16).to_be_bytes());
                code_payload.extend_from_slice(&(pc_handler as u16).to_be_bytes());
                code_payload.extend_from_slice(&cls_ex.to_be_bytes());

                if matches!(mut_kind, CodeTannMut::DropCodeTypeAnns) {
                    code_payload.extend_from_slice(&0u16.to_be_bytes());
                } else {
                    code_payload.extend_from_slice(&2u16.to_be_bytes());
                    code_payload.extend_from_slice(&u_rvta.to_be_bytes());
                    code_payload.extend_from_slice(&(rvta_payload.len() as u32).to_be_bytes());
                    code_payload.extend_from_slice(&rvta_payload);
                    code_payload.extend_from_slice(&u_rita.to_be_bytes());
                    code_payload.extend_from_slice(&(rita_payload.len() as u32).to_be_bytes());
                    code_payload.extend_from_slice(&rita_payload);
                }

                b.methods.push(TestMethod {
                    access_flags: 0x0009,
                    name_idx: u_mn,
                    desc_idx: u_md,
                    attrs: vec![(u_code, code_payload)],
                });
                b.build()
            };

        let base = fingerprint_class_bytes(&build_code_tann_class(
            false,
            false,
            CodeTannMut::None,
        ))
        .unwrap();
        let widened_reordered = fingerprint_class_bytes(&build_code_tann_class(
            true,
            true,
            CodeTannMut::None,
        ))
        .unwrap();
        assert_ne!(base.raw_sha256, widened_reordered.raw_sha256);
        assert_eq!(base.abi_sha256, widened_reordered.abi_sha256);
        assert_eq!(base.bytecode_sha256, widened_reordered.bytecode_sha256);
        assert_eq!(
            base.methods[0].canonical_code_sha256,
            widened_reordered.methods[0].canonical_code_sha256
        );
        assert!(
            compare_class_fingerprints("CodeTann.class", "java", &widened_reordered, &base)
                .is_none()
        );

        for (label, mut_kind) in [
            ("change RVTA value", CodeTannMut::ChangeRvtaValue),
            ("change RITA value", CodeTannMut::ChangeRitaValue),
            ("move visible to invisible", CodeTannMut::MoveVisibleToInvisible),
            ("shift localvar length", CodeTannMut::ShiftLocalVarLength),
            ("shift localvar slot", CodeTannMut::ShiftLocalVarSlot),
            ("shift offset target", CodeTannMut::ShiftOffsetTarget),
            ("shift type_arg index", CodeTannMut::ShiftTypeArgIndex),
            ("drop code type annotations", CodeTannMut::DropCodeTypeAnns),
        ] {
            let mutated =
                fingerprint_class_bytes(&build_code_tann_class(false, false, mut_kind)).unwrap();
            assert_ne!(
                base.bytecode_sha256, mutated.bytecode_sha256,
                "expected bytecode_sha256 change for {label}"
            );
            let diff = compare_class_fingerprints("CodeTann.class", "java", &mutated, &base)
                .unwrap_or_else(|| panic!("expected InlineOrBytecodeDrift for {label}"));
            assert_eq!(diff.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);
        }
    }

    #[test]
    fn l_stat_02_generated_sources_depending_on_git_and_versions_lock_match() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("build.gradle.kts"), "// root").unwrap();
        fs::create_dir_all(project.path().join(".git")).unwrap();
        fs::write(project.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(project.path().join("versions.lock"), "com.acme:core=2.4.1\n").unwrap();
        fs::create_dir_all(project.path().join(".gradle/8.0")).unwrap();
        fs::write(project.path().join(".gradle/8.0/daemon.lock"), "transient").unwrap();

        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec!["compileJava".to_string()],
            ..Default::default()
        };

        let report = verify_incremental_compilation_with(&cfg, |inv| {
            let has_git = inv.work_dir.join(".git/HEAD").is_file();
            let has_lock = inv.work_dir.join("versions.lock").is_file();
            assert!(has_git, ".git must be present in {}", inv.work_dir.display());
            assert!(
                has_lock,
                "versions.lock must be present in {}",
                inv.work_dir.display()
            );
            assert!(!inv.work_dir.join(".gradle/8.0/daemon.lock").exists());

            let gen_tag = format!(
                "{}:{}",
                fs::read_to_string(inv.work_dir.join(".git/HEAD"))?,
                fs::read_to_string(inv.work_dir.join("versions.lock"))?
            );
            let bytes = build_sample_class(false, 10, 42, &gen_tag, "()V", &[], None);
            let out_dir = inv.work_dir.join("build/classes/java/main/com/acme");
            fs::create_dir_all(&out_dir)?;
            fs::write(out_dir.join("GeneratedBuildInfo.class"), bytes)?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert_eq!(report.verdict, IcVerdict::Match, "{report:?}");
        assert!(report.clean_matches_incremental);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn l_stat_03_auto_discovery_restricts_to_requested_task_graph_and_keeps_explicit_strict() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("build.gradle.kts"), "// root").unwrap();
        fs::create_dir_all(project.path().join("src/main/java")).unwrap();
        fs::write(project.path().join("src/main/java/App.java"), "class App {}").unwrap();
        fs::create_dir_all(project.path().join("sub/src/main/java")).unwrap();
        fs::write(project.path().join("sub/build.gradle.kts"), "// sub").unwrap();

        let main_bytes = build_sample_class(false, 10, 42, "main", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        // Pre-existing outputs from earlier `testClasses` across root and subproject.
        let main_dir = project.path().join("build/classes/java/main/com/acme");
        let test_dir = project.path().join("build/classes/java/test/com/acme");
        let sub_main_dir = project.path().join("sub/build/classes/java/main/com/acme");
        fs::create_dir_all(&main_dir).unwrap();
        fs::create_dir_all(&test_dir).unwrap();
        fs::create_dir_all(&sub_main_dir).unwrap();
        fs::write(main_dir.join("App.class"), &main_bytes).unwrap();
        fs::write(test_dir.join("OldTest.class"), &stale_bytes).unwrap();
        fs::write(sub_main_dir.join("SubMain.class"), &stale_bytes).unwrap();

        // 1. Requesting `:compileJava` must ignore leftover `build/classes/java/test` and
        //    `sub/build/classes/java/main`, matching on `build/classes/java/main`.
        let cfg_compile_java = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            ..Default::default()
        };
        let match_report = verify_incremental_compilation_with(&cfg_compile_java, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main/com/acme");
                fs::create_dir_all(&clean_main)?;
                fs::write(clean_main.join("App.class"), &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(match_report.verdict, IcVerdict::Match, "{match_report:?}");
        assert_eq!(
            match_report.class_dirs_inspected,
            vec!["build/classes/java/main".to_string()]
        );

        // 2. Stale orphan inside the compared directory (`build/classes/java/main`) is still caught,
        //    even when leftover `build/classes/java/test` is excluded.
        fs::write(main_dir.join("StaleMainOrphan.class"), &stale_bytes).unwrap();
        let diverged_report = verify_incremental_compilation_with(&cfg_compile_java, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main/com/acme");
                fs::create_dir_all(&clean_main)?;
                fs::write(clean_main.join("App.class"), &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(diverged_report.verdict, IcVerdict::Diverged);
        assert_eq!(diverged_report.total_findings, 1);
        assert_eq!(
            diverged_report.findings[0].kind,
            IcDiscrepancyKind::StaleExtraInIncremental
        );
        assert!(diverged_report.findings[0]
            .relative_class_path
            .ends_with("StaleMainOrphan.class"));

        // 3. When `:compileJava` is `NO-SOURCE` in clean (no `build/classes/java/main` emitted),
        //    incremental-only stale classes in `build/classes/java/main` are still caught while
        //    unrelated `build/classes/java/test` stays excluded.
        let no_source_report = verify_incremental_compilation_with(&cfg_compile_java, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava NO-SOURCE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(no_source_report.verdict, IcVerdict::Diverged);
        assert!(no_source_report.scan_errors.is_empty());
        assert_eq!(
            no_source_report.class_dirs_inspected,
            vec!["build/classes/java/main".to_string()]
        );
        assert!(no_source_report
            .findings
            .iter()
            .all(|f| f.relative_class_path.starts_with("build/classes/java/main/")));

        // 4. When `:help` runs and clean produces nothing (while `build/classes/java/test` exists
        //    in inc_guard), never fall back to unconstrained `inc_guard` discovery.
        let help_cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec![":help".to_string()],
            ..Default::default()
        };
        let help_report = verify_incremental_compilation_with(&help_cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :help\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(help_report.verdict, IcVerdict::Inconclusive);
        assert!(help_report.class_dirs_inspected.is_empty());

        // 5. Explicit `--class-dir` remains strict even when clean omits that directory.
        let explicit_cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            class_dirs: vec![PathBuf::from("build/classes/java/test")],
            ..Default::default()
        };
        let explicit_report = verify_incremental_compilation_with(&explicit_cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main/com/acme");
                fs::create_dir_all(&clean_main)?;
                fs::write(clean_main.join("App.class"), &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(explicit_report.verdict, IcVerdict::Diverged);
        assert_eq!(explicit_report.scan_errors.len(), 1);
        assert!(explicit_report.scan_errors[0].contains("build/classes/java/test"));
    }

    #[test]
    fn l_stat_03_unqualified_and_empty_stdout_tasks_scope_to_matching_source_sets() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("build.gradle.kts"), "// root").unwrap();
        fs::create_dir_all(project.path().join("sub")).unwrap();
        fs::write(project.path().join("sub/build.gradle.kts"), "// sub").unwrap();

        let main_bytes = build_sample_class(false, 10, 42, "main", "()V", &[], None);
        let kt_bytes = build_sample_class(false, 10, 43, "kt", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        for (rel_file, bytes) in [
            ("build/classes/java/main/com/acme/App.class", &main_bytes),
            ("build/classes/kotlin/main/com/acme/Kt.class", &kt_bytes),
            ("build/classes/java/test/com/acme/AppTest.class", &stale_bytes),
            ("build/classes/kotlin/test/com/acme/KtTest.class", &stale_bytes),
            ("sub/build/classes/java/main/com/acme/SubApp.class", &main_bytes),
            ("sub/build/classes/java/test/com/acme/SubTest.class", &stale_bytes),
        ] {
            let p = project.path().join(rel_file);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        }

        // 1. Unqualified `compileJava` with empty stdout still scopes to `*/build/classes/java/main`,
        //    excluding `test` and `kotlin` dirs.
        let cfg_unqual = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec!["compileJava".to_string()],
            ..Default::default()
        };
        let rep_unqual = verify_incremental_compilation_with(&cfg_unqual, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                for rel in [
                    "build/classes/java/main/com/acme/App.class",
                    "sub/build/classes/java/main/com/acme/SubApp.class",
                ] {
                    let p = inv.work_dir.join(rel);
                    fs::create_dir_all(p.parent().unwrap())?;
                    fs::write(p, &main_bytes)?;
                }
            }
            Ok(ok_output(0))
        })
        .unwrap();
        assert_eq!(rep_unqual.verdict, IcVerdict::Match, "{rep_unqual:?}");
        assert_eq!(
            rep_unqual.class_dirs_inspected,
            vec![
                "build/classes/java/main".to_string(),
                "sub/build/classes/java/main".to_string(),
            ]
        );

        // 2. `compileKotlin` only compares `kotlin/main`, ignoring leftover `java/main`, `java/test`, `kotlin/test`.
        let cfg_kt = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec!["compileKotlin".to_string()],
            ..Default::default()
        };
        let rep_kt = verify_incremental_compilation_with(&cfg_kt, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let p = inv.work_dir.join("build/classes/kotlin/main/com/acme/Kt.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &kt_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileKotlin\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_kt.verdict, IcVerdict::Match, "{rep_kt:?}");
        assert_eq!(
            rep_kt.class_dirs_inspected,
            vec!["build/classes/kotlin/main".to_string()]
        );

        // 3. `:classes` compares both `java/main` and `kotlin/main` at root while ignoring `test` and `sub/*`.
        let cfg_classes = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec![":classes".to_string()],
            ..Default::default()
        };
        let rep_classes = verify_incremental_compilation_with(&cfg_classes, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let jp = inv.work_dir.join("build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(jp.parent().unwrap())?;
                fs::write(jp, &main_bytes)?;
                let kp = inv.work_dir.join("build/classes/kotlin/main/com/acme/Kt.class");
                fs::create_dir_all(kp.parent().unwrap())?;
                fs::write(kp, &kt_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileKotlin\n> Task :compileJava\n> Task :classes\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_classes.verdict, IcVerdict::Match, "{rep_classes:?}");
        assert_eq!(
            rep_classes.class_dirs_inspected,
            vec![
                "build/classes/java/main".to_string(),
                "build/classes/kotlin/main".to_string(),
            ]
        );
    }

    #[test]
    fn m_stat_02_distinct_constant_dynamic_entries_with_identical_specs_are_not_conflated() {
        let encode_bsm_attr = |bsms: &[(u16, Vec<u16>)]| -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&(bsms.len() as u16).to_be_bytes());
            for (mh, args) in bsms {
                p.extend_from_slice(&mh.to_be_bytes());
                p.extend_from_slice(&(args.len() as u16).to_be_bytes());
                for a in args {
                    p.extend_from_slice(&a.to_be_bytes());
                }
            }
            p
        };

        // 1. Within one method: `ldc_w #d1; pop; ldc_w #d1; areturn` vs `ldc_w #d1; pop; ldc_w #d2; areturn`
        //    where `#d1` and `#d2` have identical BootstrapMethods entry and NameAndType.
        // 2. Across two methods: `m1` uses `#d1` and `m2` uses `#d1` vs `#d2`.
        // 3. Reordering CP indices and BSM indices preserves canonical identity when semantics match.
        let build_condy_pair_class =
            |distinct_second_entry: bool, split_across_methods: bool, reorder_cp_and_bsm: bool| -> Vec<u8> {
                let mut b = TestClassBuilder::new();
                if reorder_cp_and_bsm {
                    let _pad = b.add_utf8("com/acme/CpReorderPadding");
                }
                let u_this = b.add_utf8("com/acme/CondyIdentity");
                let u_sup = b.add_utf8("java/lang/Object");
                let u_code = b.add_utf8("Code");
                let u_bsm_attr = b.add_utf8("BootstrapMethods");
                let u_m1 = b.add_utf8("first");
                let u_m2 = b.add_utf8("second");
                let u_md = b.add_utf8("()Ljava/lang/Object;");

                let u_bsm_cls = b.add_utf8("com/acme/Bsm");
                let cls_bsm = b.add_class(u_bsm_cls);
                let u_bsm_m = b.add_utf8("alloc");
                let u_bsm_d = b.add_utf8(
                    "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/Object;",
                );
                let nat_bsm = b.add_name_and_type(u_bsm_m, u_bsm_d);
                let mref_bsm = b.add_methodref(cls_bsm, nat_bsm);
                let mh_bsm = b.add_method_handle(6, mref_bsm);

                let u_dyn_name = b.add_utf8("token");
                let u_dyn_desc = b.add_utf8("Ljava/lang/Object;");
                let nat_dyn = b.add_name_and_type(u_dyn_name, u_dyn_desc);

                b.this_class_idx = b.add_class(u_this);
                b.super_class_idx = b.add_class(u_sup);

                let (bsms, bsm_a, bsm_b) = if reorder_cp_and_bsm {
                    (
                        vec![
                            (mh_bsm, vec![b.add_int(999)]), // unused padding BSM #0
                            (mh_bsm, vec![]),
                            (mh_bsm, vec![]),
                        ],
                        2u16,
                        1u16,
                    )
                } else {
                    (vec![(mh_bsm, vec![])], 0u16, 0u16)
                };

                let (d1, d2) = if reorder_cp_and_bsm {
                    let second = if distinct_second_entry {
                        b.add_dynamic(bsm_b, nat_dyn)
                    } else {
                        0
                    };
                    let _extra = b.add_utf8("extra/padding");
                    let first = b.add_dynamic(bsm_a, nat_dyn);
                    (first, if distinct_second_entry { second } else { first })
                } else {
                    let first = b.add_dynamic(bsm_a, nat_dyn);
                    let second = if distinct_second_entry {
                        b.add_dynamic(bsm_b, nat_dyn)
                    } else {
                        first
                    };
                    (first, second)
                };

                if split_across_methods {
                    let c1 = [0x13, (d1 >> 8) as u8, d1 as u8, 0xb0]; // ldc_w d1, areturn
                    let c2 = [0x13, (d2 >> 8) as u8, d2 as u8, 0xb0]; // ldc_w d2, areturn
                    let (n1, n2, k1, k2) = if reorder_cp_and_bsm {
                        (u_m2, u_m1, c2, c1)
                    } else {
                        (u_m1, u_m2, c1, c2)
                    };
                    b.methods.push(TestMethod {
                        access_flags: 0x0009,
                        name_idx: n1,
                        desc_idx: u_md,
                        attrs: vec![(u_code, encode_code_attr(2, 1, &k1, None))],
                    });
                    b.methods.push(TestMethod {
                        access_flags: 0x0009,
                        name_idx: n2,
                        desc_idx: u_md,
                        attrs: vec![(u_code, encode_code_attr(2, 1, &k2, None))],
                    });
                } else {
                    // ldc_w d1; pop; ldc_w d2; areturn
                    let code = [
                        0x13,
                        (d1 >> 8) as u8,
                        d1 as u8,
                        0x57,
                        0x13,
                        (d2 >> 8) as u8,
                        d2 as u8,
                        0xb0,
                    ];
                    b.methods.push(TestMethod {
                        access_flags: 0x0009,
                        name_idx: u_m1,
                        desc_idx: u_md,
                        attrs: vec![(u_code, encode_code_attr(2, 1, &code, None))],
                    });
                }

                b.class_attrs.push((u_bsm_attr, encode_bsm_attr(&bsms)));
                b.build()
            };

        // Single-method: distinct entries must NOT be conflated.
        let same_single = fingerprint_class_bytes(&build_condy_pair_class(false, false, false)).unwrap();
        let diff_single = fingerprint_class_bytes(&build_condy_pair_class(true, false, false)).unwrap();
        assert_ne!(same_single.bytecode_sha256, diff_single.bytecode_sha256);
        let diff_rep = compare_class_fingerprints(
            "CondyIdentity.class",
            "java",
            &same_single,
            &diff_single,
        )
        .expect("distinct CONSTANT_Dynamic entries in same method must diverge");
        assert_eq!(diff_rep.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);

        // Reordered CP & shifted BSMs with same semantics must still match with 0 false positives.
        let same_single_reordered =
            fingerprint_class_bytes(&build_condy_pair_class(false, false, true)).unwrap();
        assert_eq!(
            same_single.bytecode_sha256,
            same_single_reordered.bytecode_sha256
        );
        assert!(compare_class_fingerprints(
            "CondyIdentity.class",
            "java",
            &same_single_reordered,
            &same_single
        )
        .is_none());

        let diff_single_reordered =
            fingerprint_class_bytes(&build_condy_pair_class(true, false, true)).unwrap();
        assert_eq!(
            diff_single.bytecode_sha256,
            diff_single_reordered.bytecode_sha256
        );
        assert!(compare_class_fingerprints(
            "CondyIdentity.class",
            "java",
            &diff_single_reordered,
            &diff_single
        )
        .is_none());

        // Cross-method: sharing #d1 across m1/m2 vs using #d1 in m1 and #d2 in m2 must diverge.
        let same_multi = fingerprint_class_bytes(&build_condy_pair_class(false, true, false)).unwrap();
        let diff_multi = fingerprint_class_bytes(&build_condy_pair_class(true, true, false)).unwrap();
        assert_eq!(
            same_multi.methods[0].canonical_code_sha256,
            diff_multi.methods[0].canonical_code_sha256
        );
        assert_ne!(
            same_multi.methods[1].canonical_code_sha256,
            diff_multi.methods[1].canonical_code_sha256
        );
        assert_ne!(same_multi.bytecode_sha256, diff_multi.bytecode_sha256);
        assert_eq!(
            compare_class_fingerprints("CondyIdentity.class", "java", &same_multi, &diff_multi)
                .expect("distinct CONSTANT_Dynamic entries across methods must diverge")
                .kind,
            IcDiscrepancyKind::InlineOrBytecodeDrift
        );
        let diff_multi_reordered =
            fingerprint_class_bytes(&build_condy_pair_class(true, true, true)).unwrap();
        assert_eq!(
            diff_multi.bytecode_sha256,
            diff_multi_reordered.bytecode_sha256
        );

        // Nested inside BootstrapMethods static args: [d1, d1] vs [d1, d2] must diverge.
        let build_nested_bsm_arg_class = |distinct_second_arg: bool| -> Vec<u8> {
            let mut b = TestClassBuilder::new();
            let u_this = b.add_utf8("com/acme/CondyNested");
            let u_sup = b.add_utf8("java/lang/Object");
            let u_code = b.add_utf8("Code");
            let u_bsm_attr = b.add_utf8("BootstrapMethods");
            let u_mn = b.add_utf8("call");
            let u_md = b.add_utf8("()Ljava/lang/Object;");
            let u_bsm_cls = b.add_utf8("com/acme/Bsm");
            let cls_bsm = b.add_class(u_bsm_cls);
            let u_bsm_m = b.add_utf8("boot");
            let u_bsm_d = b.add_utf8("()Ljava/lang/Object;");
            let nat = b.add_name_and_type(u_bsm_m, u_bsm_d);
            let mref = b.add_methodref(cls_bsm, nat);
            let mh = b.add_method_handle(6, mref);

            b.this_class_idx = b.add_class(u_this);
            b.super_class_idx = b.add_class(u_sup);

            let d1 = b.add_dynamic(0, nat);
            let d2 = if distinct_second_arg {
                b.add_dynamic(0, nat)
            } else {
                d1
            };
            let indy = b.add_invoke_dynamic(1, nat);
            let code = [0xba, (indy >> 8) as u8, indy as u8, 0, 0, 0xb0];
            b.methods.push(TestMethod {
                access_flags: 0x0009,
                name_idx: u_mn,
                desc_idx: u_md,
                attrs: vec![(u_code, encode_code_attr(2, 1, &code, None))],
            });
            b.class_attrs.push((
                u_bsm_attr,
                encode_bsm_attr(&[(mh, vec![]), (mh, vec![d1, d2])]),
            ));
            b.build()
        };

        let nested_same = fingerprint_class_bytes(&build_nested_bsm_arg_class(false)).unwrap();
        let nested_diff = fingerprint_class_bytes(&build_nested_bsm_arg_class(true)).unwrap();
        assert_ne!(nested_same.bytecode_sha256, nested_diff.bytecode_sha256);
        assert_eq!(
            compare_class_fingerprints("CondyNested.class", "java", &nested_same, &nested_diff)
                .expect("distinct nested CONSTANT_Dynamic static args must diverge")
                .kind,
            IcDiscrepancyKind::InlineOrBytecodeDrift
        );
    }

    #[test]
    fn m_stat_03_maps_custom_project_dirs_and_marks_unattributed_inc_dirs_inconclusive() {
        let main_bytes = build_sample_class(false, 10, 42, "app", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        // 1. Groovy settings.gradle: `project(':api').projectDir = file('modules/api')`
        //    Clean runs `:app:compileJava` and `:api:compileJava NO-SOURCE`; stale class in
        //    `modules/api/build/classes/java/main` must be caught as Diverged (not falsely Match).
        let proj_groovy = tempdir().unwrap();
        fs::write(
            proj_groovy.path().join("settings.gradle"),
            "rootProject.name = 'demo'\n\
             include ':app', ':api', ':other'\n\
             project(':api').projectDir = file('modules/api')\n\
             project(':other').projectDir = file('modules/other')\n",
        )
        .unwrap();
        fs::write(proj_groovy.path().join("build.gradle"), "// root\n").unwrap();
        fs::create_dir_all(proj_groovy.path().join("app/build/classes/java/main/com/acme")).unwrap();
        fs::write(proj_groovy.path().join("app/build.gradle"), "// app\n").unwrap();
        fs::create_dir_all(
            proj_groovy
                .path()
                .join("modules/api/build/classes/java/main/com/acme"),
        )
        .unwrap();
        // Deliberately omit `modules/api/build.gradle` (subprojects {} convention) to also verify
        // clean_guard never inherits stale build/ classes from mapped subprojects.
        fs::create_dir_all(
            proj_groovy
                .path()
                .join("modules/other/build/classes/java/main/com/acme"),
        )
        .unwrap();
        fs::write(
            proj_groovy.path().join("modules/other/build.gradle"),
            "// other\n",
        )
        .unwrap();
        fs::write(
            proj_groovy
                .path()
                .join("app/build/classes/java/main/com/acme/App.class"),
            &main_bytes,
        )
        .unwrap();
        fs::write(
            proj_groovy
                .path()
                .join("modules/api/build/classes/java/main/com/acme/StaleApi.class"),
            &stale_bytes,
        )
        .unwrap();
        fs::write(
            proj_groovy
                .path()
                .join("modules/other/build/classes/java/main/com/acme/Other.class"),
            &stale_bytes,
        )
        .unwrap();

        let cfg_groovy = VerifyIcConfig {
            project_dir: proj_groovy.path().to_path_buf(),
            tasks: vec![":app:compileJava".to_string(), ":api:compileJava".to_string()],
            ..Default::default()
        };
        let rep_groovy = verify_incremental_compilation_with(&cfg_groovy, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let p = inv
                    .work_dir
                    .join("app/build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :api:compileJava NO-SOURCE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_groovy.verdict, IcVerdict::Diverged, "{rep_groovy:?}");
        assert!(!rep_groovy.clean_matches_incremental);
        assert_eq!(rep_groovy.total_findings, 1);
        assert_eq!(
            rep_groovy.findings[0].kind,
            IcDiscrepancyKind::StaleExtraInIncremental
        );
        assert_eq!(
            rep_groovy.findings[0].relative_class_path,
            "modules/api/build/classes/java/main/com/acme/StaleApi.class"
        );
        // `:other` (mapped to `modules/other`) was NOT in task graph, so it stays excluded.
        assert!(!rep_groovy
            .class_dirs_inspected
            .iter()
            .any(|d| d.contains("modules/other")));

        // 2. Kotlin DSL settings.gradle.kts with nested project path `:services:auth` mapped via File(rootDir, ...).
        let proj_kts = tempdir().unwrap();
        fs::write(
            proj_kts.path().join("settings.gradle.kts"),
            "include(\":services:auth\")\n\
             project(\":services:auth\").projectDir = File(rootDir, \"backend/auth\")\n",
        )
        .unwrap();
        fs::create_dir_all(
            proj_kts
                .path()
                .join("backend/auth/build/classes/kotlin/main/com/acme"),
        )
        .unwrap();
        fs::write(
            proj_kts.path().join("backend/auth/build.gradle.kts"),
            "// auth\n",
        )
        .unwrap();
        fs::write(
            proj_kts
                .path()
                .join("backend/auth/build/classes/kotlin/main/com/acme/AuthStale.class"),
            &stale_bytes,
        )
        .unwrap();
        let cfg_kts = VerifyIcConfig {
            project_dir: proj_kts.path().to_path_buf(),
            tasks: vec![":services:auth:compileKotlin".to_string()],
            ..Default::default()
        };
        let rep_kts = verify_incremental_compilation_with(&cfg_kts, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :services:auth:compileKotlin NO-SOURCE\nBUILD SUCCESSFUL\n"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_kts.verdict, IcVerdict::Diverged, "{rep_kts:?}");
        assert_eq!(
            rep_kts.findings[0].relative_class_path,
            "backend/auth/build/classes/kotlin/main/com/acme/AuthStale.class"
        );

        // 3. Dynamic settings.gradle (unparseable statically) without runtime project map:
        //    even when `:app` matches clean, unattributed incremental-only `modules/api` must
        //    yield Inconclusive rather than falsely claiming Match.
        let proj_dyn = tempdir().unwrap();
        fs::write(
            proj_dyn.path().join("settings.gradle"),
            "['app', 'api'].each { name ->\n\
               include \":$name\"\n\
               if (name == 'api') { project(\":$name\").projectDir = file(\"modules/$name\") }\n\
             }\n",
        )
        .unwrap();
        fs::create_dir_all(proj_dyn.path().join("app/build/classes/java/main/com/acme")).unwrap();
        fs::write(proj_dyn.path().join("app/build.gradle"), "// app\n").unwrap();
        fs::create_dir_all(
            proj_dyn
                .path()
                .join("modules/api/build/classes/java/main/com/acme"),
        )
        .unwrap();
        fs::write(proj_dyn.path().join("modules/api/build.gradle"), "// api\n").unwrap();
        fs::write(
            proj_dyn
                .path()
                .join("app/build/classes/java/main/com/acme/App.class"),
            &main_bytes,
        )
        .unwrap();
        fs::write(
            proj_dyn
                .path()
                .join("modules/api/build/classes/java/main/com/acme/StaleApi.class"),
            &stale_bytes,
        )
        .unwrap();

        let cfg_dyn = VerifyIcConfig {
            project_dir: proj_dyn.path().to_path_buf(),
            tasks: vec![":app:compileJava".to_string(), ":api:compileJava".to_string()],
            ..Default::default()
        };
        let rep_dyn_no_rt = verify_incremental_compilation_with(&cfg_dyn, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let p = inv
                    .work_dir
                    .join("app/build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :api:compileJava NO-SOURCE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_dyn_no_rt.verdict, IcVerdict::Inconclusive, "{rep_dyn_no_rt:?}");
        assert!(!rep_dyn_no_rt.clean_matches_incremental);
        assert!(
            rep_dyn_no_rt
                .verdict_reason
                .contains("modules/api/build/classes/java/main"),
            "{}",
            rep_dyn_no_rt.verdict_reason
        );

        // 4. Same dynamic settings.gradle when Gradle's runtime `--init-script` writes the project map:
        //    `modules/api` IS attributed to `:api`, so stale class is caught as Diverged, and when
        //    only `:app:compileJava` runs, `modules/api` is safely excluded -> Match.
        let simulate_init_script = |inv: &GradleInvocation| {
            if let Some(pos) = inv.args.iter().position(|a| a == "--init-script") {
                let script = fs::read_to_string(&inv.args[pos + 1]).unwrap();
                let marker = "new File(isRoot ? '";
                let start = script.find(marker).unwrap() + marker.len();
                let end = script[start..].find('\'').unwrap() + start;
                let root_out = PathBuf::from(&script[start..end]);
                fs::create_dir_all(root_out.parent().unwrap()).unwrap();
                let payload = format!(
                    ":\t{}\n:app\t{}\n:api\t{}\n",
                    inv.work_dir.display(),
                    inv.work_dir.join("app").display(),
                    inv.work_dir.join("modules/api").display(),
                );
                fs::write(root_out, payload).unwrap();
            }
        };

        let rep_dyn_rt = verify_incremental_compilation_with(&cfg_dyn, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                simulate_init_script(inv);
                let p = inv
                    .work_dir
                    .join("app/build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :api:compileJava NO-SOURCE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_dyn_rt.verdict, IcVerdict::Diverged, "{rep_dyn_rt:?}");
        assert_eq!(
            rep_dyn_rt.findings[0].relative_class_path,
            "modules/api/build/classes/java/main/com/acme/StaleApi.class"
        );

        let cfg_app_only = VerifyIcConfig {
            project_dir: proj_dyn.path().to_path_buf(),
            tasks: vec![":app:compileJava".to_string()],
            ..Default::default()
        };
        let rep_app_only = verify_incremental_compilation_with(&cfg_app_only, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                simulate_init_script(inv);
                let p = inv
                    .work_dir
                    .join("app/build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &main_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_app_only.verdict, IcVerdict::Match, "{rep_app_only:?}");
        assert_eq!(
            rep_app_only.class_dirs_inspected,
            vec!["app/build/classes/java/main".to_string()]
        );
    }

    #[test]
    fn n_stat_02_merkle_cp_resolver_prevents_dag_amplification_and_enforces_budgets() {
        let encode_bsm_attr = |bsms: &[(u16, Vec<u16>)]| -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&(bsms.len() as u16).to_be_bytes());
            for (mh, args) in bsms {
                p.extend_from_slice(&mh.to_be_bytes());
                p.extend_from_slice(&(args.len() as u16).to_be_bytes());
                for a in args {
                    p.extend_from_slice(&a.to_be_bytes());
                }
            }
            p
        };

        // 1. 22-level 4-ary diamond DAG (4^22 = 17.6 trillion paths without Merkle memoization)
        //    resolves instantly with fixed-size 32-byte memoized digests.
        let mut dag_b = TestClassBuilder::new();
        let u_this = dag_b.add_utf8("com/acme/BigDag");
        let u_sup = dag_b.add_utf8("java/lang/Object");
        let u_code = dag_b.add_utf8("Code");
        let u_bsm_attr = dag_b.add_utf8("BootstrapMethods");
        let u_mn = dag_b.add_utf8("dag");
        let u_md = dag_b.add_utf8("()Ljava/lang/Object;");
        let u_bsm_cls = dag_b.add_utf8("com/acme/Bsm");
        let cls_bsm = dag_b.add_class(u_bsm_cls);
        let u_bsm_m = dag_b.add_utf8("combine");
        let u_bsm_d = dag_b.add_utf8("()Ljava/lang/Object;");
        let nat_bsm = dag_b.add_name_and_type(u_bsm_m, u_bsm_d);
        let mref_bsm = dag_b.add_methodref(cls_bsm, nat_bsm);
        let mh_bsm = dag_b.add_method_handle(6, mref_bsm);
        let nat_dyn = dag_b.add_name_and_type(u_mn, u_md);
        dag_b.this_class_idx = dag_b.add_class(u_this);
        dag_b.super_class_idx = dag_b.add_class(u_sup);

        let mut dag_bsms = vec![(mh_bsm, vec![dag_b.add_int(42)])];
        for level in 0..10u16 {
            let prev_dyn = dag_b.add_dynamic(level, nat_dyn);
            dag_bsms.push((mh_bsm, vec![prev_dyn, prev_dyn, prev_dyn, prev_dyn]));
        }
        let top_dyn = dag_b.add_dynamic(10, nat_dyn);
        let dag_code = [0x13, (top_dyn >> 8) as u8, top_dyn as u8, 0xb0];
        dag_b.methods.push(TestMethod {
            access_flags: 0x0009,
            name_idx: u_mn,
            desc_idx: u_md,
            attrs: vec![(u_code, encode_code_attr(2, 1, &dag_code, None))],
        });
        dag_b.class_attrs.push((u_bsm_attr, encode_bsm_attr(&dag_bsms)));
        assert!(fingerprint_class_bytes(&dag_b.build()).is_ok());

        // 2. Aggregate node budget rejects pathological BSM fanout exceeding MAX_CP_RESOLVE_NODES.
        let mut fanout_b = TestClassBuilder::new();
        let u_this = fanout_b.add_utf8("com/acme/Fanout");
        let u_sup = fanout_b.add_utf8("java/lang/Object");
        let u_bsm_attr = fanout_b.add_utf8("BootstrapMethods");
        let u_bsm_cls = fanout_b.add_utf8("com/acme/Bsm");
        let cls_bsm = fanout_b.add_class(u_bsm_cls);
        let u_m = fanout_b.add_utf8("boot");
        let u_d = fanout_b.add_utf8("()Ljava/lang/Object;");
        let nat = fanout_b.add_name_and_type(u_m, u_d);
        let mref = fanout_b.add_methodref(cls_bsm, nat);
        let mh = fanout_b.add_method_handle(6, mref);
        let arg_int = fanout_b.add_int(7);
        fanout_b.this_class_idx = fanout_b.add_class(u_this);
        fanout_b.super_class_idx = fanout_b.add_class(u_sup);

        let args_512 = vec![arg_int; 512];
        let bsms_300: Vec<(u16, Vec<u16>)> = (0..300).map(|_| (mh, args_512.clone())).collect();
        fanout_b
            .class_attrs
            .push((u_bsm_attr, encode_bsm_attr(&bsms_300)));
        let node_err = fingerprint_class_bytes(&fanout_b.build()).unwrap_err();
        assert!(
            node_err.to_string().contains("node budget"),
            "expected node budget error, got: {node_err}"
        );

        // 3. Aggregate byte budget enforces cap on encoded bytes resolved.
        let big_str = "x".repeat(4096);
        let mut cp_entries = vec![None];
        cp_entries.push(Some(CpEntry::Utf8(Mutf8String::from_mutf8(big_str.as_bytes()))));
        cp_entries.push(Some(CpEntry::StringRef(1)));
        let cp = ConstantPool { entries: cp_entries };
        let mut tiny_budget_resolver = CanonicalCpResolver::with_budget(&cp, &[], 1024, 1024);
        let byte_err = tiny_budget_resolver.resolve_cp(2, 0).unwrap_err();
        assert!(
            byte_err.to_string().contains("byte budget"),
            "expected byte budget error, got: {byte_err}"
        );
    }

    #[test]
    fn n_stat_03_bootstrap_merkle_digest_is_injective_with_count_tags_and_length_framing() {
        let encode_bsm_attr = |bsms: &[(u16, Vec<u16>)]| -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&(bsms.len() as u16).to_be_bytes());
            for (mh, args) in bsms {
                p.extend_from_slice(&mh.to_be_bytes());
                p.extend_from_slice(&(args.len() as u16).to_be_bytes());
                for a in args {
                    p.extend_from_slice(&a.to_be_bytes());
                }
            }
            p
        };

        let build_with_bsm_args = |make_args: &dyn Fn(&mut TestClassBuilder) -> Vec<u16>,
                                   dyn_name: &str,
                                   dyn_desc: &str|
         -> Vec<u8> {
            let mut b = TestClassBuilder::new();
            let u_this = b.add_utf8("com/acme/InjectiveBsm");
            let u_sup = b.add_utf8("java/lang/Object");
            let u_code = b.add_utf8("Code");
            let u_bsm_attr = b.add_utf8("BootstrapMethods");
            let u_mn = b.add_utf8("run");
            let u_md = b.add_utf8("()Ljava/lang/Object;");
            let u_bsm_cls = b.add_utf8("com/acme/Bsm");
            let cls_bsm = b.add_class(u_bsm_cls);
            let u_bsm_m = b.add_utf8("boot");
            let u_bsm_d = b.add_utf8("()Ljava/lang/Object;");
            let nat_bsm = b.add_name_and_type(u_bsm_m, u_bsm_d);
            let mref_bsm = b.add_methodref(cls_bsm, nat_bsm);
            let mh_bsm = b.add_method_handle(6, mref_bsm);

            let u_dyn_name = b.add_utf8(dyn_name);
            let u_dyn_desc = b.add_utf8(dyn_desc);
            let nat_dyn = b.add_name_and_type(u_dyn_name, u_dyn_desc);

            b.this_class_idx = b.add_class(u_this);
            b.super_class_idx = b.add_class(u_sup);

            let args = make_args(&mut b);
            let indy = b.add_invoke_dynamic(0, nat_dyn);
            let code = [0xba, (indy >> 8) as u8, indy as u8, 0, 0, 0xb0];
            b.methods.push(TestMethod {
                access_flags: 0x0009,
                name_idx: u_mn,
                desc_idx: u_md,
                attrs: vec![(u_code, encode_code_attr(2, 1, &code, None))],
            });
            b.class_attrs
                .push((u_bsm_attr, encode_bsm_attr(&[(mh_bsm, args)])));
            b.build()
        };

        // 1. Two Class args [Class("A"), Class("B")] vs single [Class("A,Class:B")] must NOT collide.
        let two_classes = fingerprint_class_bytes(&build_with_bsm_args(
            &|b| {
                let ua = b.add_utf8("A");
                let ub = b.add_utf8("B");
                vec![b.add_class(ua), b.add_class(ub)]
            },
            "call",
            "()Ljava/lang/Object;",
        ))
        .unwrap();
        let single_combined_class = fingerprint_class_bytes(&build_with_bsm_args(
            &|b| {
                let uab = b.add_utf8("A,Class:B");
                vec![b.add_class(uab)]
            },
            "call",
            "()Ljava/lang/Object;",
        ))
        .unwrap();
        assert_ne!(
            two_classes.bytecode_sha256,
            single_combined_class.bytecode_sha256
        );
        let diff_cls = compare_class_fingerprints(
            "InjectiveBsm.class",
            "java",
            &two_classes,
            &single_combined_class,
        )
        .expect("two Class args vs single comma-joined Class arg must diverge");
        assert_eq!(diff_cls.kind, IcDiscrepancyKind::InlineOrBytecodeDrift);

        // 2. Two String args [Str("a"), Str("b")] vs single [Str("a\",Str:\"b")] must NOT collide.
        let two_strs = fingerprint_class_bytes(&build_with_bsm_args(
            &|b| {
                let ua = b.add_utf8("a");
                let ub = b.add_utf8("b");
                vec![b.add_string(ua), b.add_string(ub)]
            },
            "call",
            "()Ljava/lang/Object;",
        ))
        .unwrap();
        let single_combined_str = fingerprint_class_bytes(&build_with_bsm_args(
            &|b| {
                let uab = b.add_utf8("a\",Str:\"b");
                vec![b.add_string(uab)]
            },
            "call",
            "()Ljava/lang/Object;",
        ))
        .unwrap();
        assert_ne!(two_strs.bytecode_sha256, single_combined_str.bytecode_sha256);

        // 3. Tag separation: [Class("X")] vs [StringRef("X")] must NOT collide.
        let as_class = fingerprint_class_bytes(&build_with_bsm_args(
            &|b| {
                let ux = b.add_utf8("X");
                vec![b.add_class(ux)]
            },
            "call",
            "()Ljava/lang/Object;",
        ))
        .unwrap();
        let as_string = fingerprint_class_bytes(&build_with_bsm_args(
            &|b| {
                let ux = b.add_utf8("X");
                vec![b.add_string(ux)]
            },
            "call",
            "()Ljava/lang/Object;",
        ))
        .unwrap();
        assert_ne!(as_class.bytecode_sha256, as_string.bytecode_sha256);

        // 4. InvokeDynamic NameAndType length framing: ("a:b", "c") vs ("a", "b:c") must NOT collide.
        let nat_left = fingerprint_class_bytes(&build_with_bsm_args(&|_| vec![], "a:b", "c")).unwrap();
        let nat_right =
            fingerprint_class_bytes(&build_with_bsm_args(&|_| vec![], "a", "b:c")).unwrap();
        assert_ne!(nat_left.bytecode_sha256, nat_right.bytecode_sha256);
    }

    #[test]
    fn n_stat_04_verify_ic_rejects_project_dir_overrides_and_strips_in_arg_builder() {
        let project = tempdir().unwrap();
        let orig = tempdir().unwrap();
        let orig_str = orig.path().to_string_lossy().into_owned();

        let override_cases = [
            (
                vec!["-p".to_string(), orig_str.clone()],
                vec!["classes".to_string()],
                "-p",
            ),
            (
                vec![format!("-p{orig_str}")],
                vec!["classes".to_string()],
                "-p",
            ),
            (
                vec!["--project-dir".to_string(), orig_str.clone()],
                vec!["classes".to_string()],
                "--project-dir",
            ),
            (
                vec![format!("--project-dir={orig_str}")],
                vec!["classes".to_string()],
                "--project-dir=",
            ),
            (
                Vec::new(),
                vec!["classes".to_string(), "-p".to_string(), orig_str.clone()],
                "-p",
            ),
            (
                Vec::new(),
                vec!["classes".to_string(), format!("-p{orig_str}")],
                "-p",
            ),
            (
                Vec::new(),
                vec![
                    "classes".to_string(),
                    "--project-dir".to_string(),
                    orig_str.clone(),
                ],
                "--project-dir",
            ),
            (
                Vec::new(),
                vec!["classes".to_string(), format!("--project-dir={orig_str}")],
                "--project-dir=",
            ),
        ];

        for (gradle_args, tasks, expected_substr) in override_cases {
            let cfg = VerifyIcConfig {
                project_dir: project.path().to_path_buf(),
                tasks: tasks.clone(),
                gradle_args: gradle_args.clone(),
                ..Default::default()
            };
            let report = verify_incremental_compilation_with(&cfg, |_| {
                panic!("runner must not be called when project-dir override is present");
            })
            .unwrap();
            assert_eq!(report.verdict, IcVerdict::Inconclusive);
            assert!(!report.clean_matches_incremental);
            assert!(
                report.verdict_reason.contains(expected_substr),
                "{}",
                report.verdict_reason
            );

            // Defense in depth: `build_ic_gradle_args` also strips `-p` / `--project-dir` and their path args.
            let built = build_ic_gradle_args(&tasks, &gradle_args, &[]);
            assert!(
                !built.iter().any(|a| a == "-p"
                    || a.starts_with("-p")
                    || a == "--project-dir"
                    || a.starts_with("--project-dir=")
                    || a == &orig_str),
                "built IC args leaked project-dir override: {built:?}"
            );
        }

        // Benign flags `-P...`, `--parallel`, `--project-cache-dir` are preserved.
        let benign = build_ic_gradle_args(
            &["classes".to_string()],
            &[
                "-Pfoo=bar".to_string(),
                "--parallel".to_string(),
                "--project-cache-dir".to_string(),
                "/tmp/cache".to_string(),
            ],
            &[],
        );
        assert!(benign.contains(&"-Pfoo=bar".to_string()), "{benign:?}");
        assert!(benign.contains(&"--parallel".to_string()), "{benign:?}");
        assert!(benign.contains(&"--project-cache-dir".to_string()), "{benign:?}");
        assert!(benign.contains(&"/tmp/cache".to_string()), "{benign:?}");
    }

    #[cfg(unix)]
    #[test]
    fn o_stat_03_handles_symlinked_classes_and_package_dirs_safely() {
        use std::os::unix::fs::symlink;

        let fresh_bytes = build_sample_class(false, 10, 42, "fresh", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        // 1. Contained symlinked `.class` files and symlinked package directories (including diamond
        //    non-cyclic shared directories) are collected and compared cleanly.
        let project = tempdir().unwrap();
        let shared = project.path().join("shared");
        let shared_pkg = shared.join("pkg");
        fs::create_dir_all(&shared_pkg).unwrap();
        fs::write(shared.join("AppTarget.class"), &fresh_bytes).unwrap();
        fs::write(shared_pkg.join("Helper.class"), &fresh_bytes).unwrap();

        let inc_main = project.path().join("build/classes/java/main");
        fs::create_dir_all(inc_main.join("com/acme")).unwrap();
        fs::create_dir_all(inc_main.join("com/diamond")).unwrap();
        symlink(
            shared.join("AppTarget.class"),
            inc_main.join("com/acme/App.class"),
        )
        .unwrap();
        symlink(&shared_pkg, inc_main.join("com/pkg")).unwrap();
        symlink(&shared_pkg, inc_main.join("com/diamond/pkg")).unwrap();

        let cfg = VerifyIcConfig {
            project_dir: project.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            ..Default::default()
        };
        let match_report = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main");
                fs::create_dir_all(clean_main.join("com/acme"))?;
                fs::create_dir_all(clean_main.join("com/pkg"))?;
                fs::create_dir_all(clean_main.join("com/diamond/pkg"))?;
                fs::write(clean_main.join("com/acme/App.class"), &fresh_bytes)?;
                fs::write(clean_main.join("com/pkg/Helper.class"), &fresh_bytes)?;
                fs::write(clean_main.join("com/diamond/pkg/Helper.class"), &fresh_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(match_report.verdict, IcVerdict::Match, "{match_report:?}");
        assert!(match_report.scan_errors.is_empty(), "{:?}", match_report.scan_errors);
        assert_eq!(match_report.classes_compared, 3);

        // Divergence inside a symlinked `.class` file is caught instead of silently skipped.
        let diverged_report = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main");
                fs::create_dir_all(clean_main.join("com/acme"))?;
                fs::create_dir_all(clean_main.join("com/pkg"))?;
                fs::create_dir_all(clean_main.join("com/diamond/pkg"))?;
                fs::write(clean_main.join("com/acme/App.class"), &stale_bytes)?;
                fs::write(clean_main.join("com/pkg/Helper.class"), &fresh_bytes)?;
                fs::write(clean_main.join("com/diamond/pkg/Helper.class"), &fresh_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(diverged_report.verdict, IcVerdict::Diverged);
        assert_eq!(diverged_report.total_findings, 1);
        assert_eq!(
            diverged_report.findings[0].relative_class_path,
            "build/classes/java/main/com/acme/App.class"
        );

        // 2. Unattributed incremental-only class dir holding only symlinked `.class` files is still
        //    detected by `dir_contains_class_files` and surfaces as Inconclusive.
        let unattr_proj = tempdir().unwrap();
        fs::write(
            unattr_proj.path().join("settings.gradle"),
            "['subcustom'].each { name ->\n\
               include \":$name\"\n\
               project(\":$name\").projectDir = file(name)\n\
             }\n",
        )
        .unwrap();
        let unattr_shared = unattr_proj.path().join("shared");
        fs::create_dir_all(&unattr_shared).unwrap();
        fs::write(unattr_shared.join("Extra.class"), &fresh_bytes).unwrap();
        fs::create_dir_all(unattr_proj.path().join("subcustom")).unwrap();
        fs::write(unattr_proj.path().join("subcustom/build.gradle"), "// subcustom\n").unwrap();
        let unattr_main = unattr_proj.path().join("subcustom/build/classes/java/main/com/acme");
        fs::create_dir_all(&unattr_main).unwrap();
        symlink(unattr_shared.join("Extra.class"), unattr_main.join("Extra.class")).unwrap();
        let main_real = unattr_proj.path().join("build/classes/java/main/com/acme");
        fs::create_dir_all(&main_real).unwrap();
        fs::write(main_real.join("App.class"), &fresh_bytes).unwrap();
        let unattr_cfg = VerifyIcConfig {
            project_dir: unattr_proj.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            ..Default::default()
        };
        let unattr_report = verify_incremental_compilation_with(&unattr_cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main/com/acme");
                fs::create_dir_all(&clean_main)?;
                fs::write(clean_main.join("App.class"), &fresh_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(unattr_report.verdict, IcVerdict::Inconclusive);
        assert!(
            unattr_report.verdict_reason.contains("subcustom/build/classes/java/main"),
            "{}",
            unattr_report.verdict_reason
        );

        // 3. Escaping symlink (both `.class` file and package dir) records explicit scan_errors
        //    and produces `Inconclusive` rather than reading outside the build root or falsely
        //    reporting `MissingInIncremental`.
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("Secret.class"), &fresh_bytes).unwrap();
        fs::create_dir_all(outside.path().join("ext_pkg")).unwrap();
        fs::write(outside.path().join("ext_pkg/Ext.class"), &fresh_bytes).unwrap();

        let esc_inc = tempdir().unwrap();
        let esc_clean = tempdir().unwrap();
        let esc_inc_pkg = esc_inc.path().join("build/classes/java/main/com/acme");
        let esc_clean_pkg = esc_clean.path().join("build/classes/java/main/com/acme");
        fs::create_dir_all(&esc_inc_pkg).unwrap();
        fs::create_dir_all(&esc_clean_pkg).unwrap();
        fs::create_dir_all(esc_clean.path().join("build/classes/java/main/com/ext")).unwrap();
        symlink(outside.path().join("Secret.class"), esc_inc_pkg.join("Secret.class")).unwrap();
        symlink(
            outside.path().join("ext_pkg"),
            esc_inc.path().join("build/classes/java/main/com/ext"),
        )
        .unwrap();
        fs::write(esc_clean_pkg.join("Secret.class"), &fresh_bytes).unwrap();
        fs::write(
            esc_clean.path().join("build/classes/java/main/com/ext/Ext.class"),
            &fresh_bytes,
        )
        .unwrap();

        let esc_summary = compare_compiled_trees(esc_inc.path(), esc_clean.path(), &[], 16).unwrap();
        assert_eq!(esc_summary.total_findings, 0, "{esc_summary:?}");
        assert_eq!(esc_summary.scan_errors.len(), 2, "{esc_summary:?}");
        assert!(
            esc_summary
                .scan_errors
                .iter()
                .all(|e| e.contains("outside build root")),
            "{:?}",
            esc_summary.scan_errors
        );

        let esc_proj = tempdir().unwrap();
        let esc_cfg = VerifyIcConfig {
            project_dir: esc_proj.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            ..Default::default()
        };
        let esc_report = verify_incremental_compilation_with(&esc_cfg, |inv| {
            let pkg = inv.work_dir.join("build/classes/java/main/com/acme");
            fs::create_dir_all(&pkg)?;
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                fs::write(pkg.join("Secret.class"), &fresh_bytes)?;
            } else {
                symlink(outside.path().join("Secret.class"), pkg.join("Secret.class"))?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(esc_report.verdict, IcVerdict::Inconclusive);
        assert!(
            esc_report
                .scan_errors
                .iter()
                .any(|e| e.contains("outside build root")),
            "{:?}",
            esc_report.scan_errors
        );

        // 4. Dangling/broken `.class` symlink -> explicit scan error + Inconclusive.
        let broken_report = verify_incremental_compilation_with(&esc_cfg, |inv| {
            let pkg = inv.work_dir.join("build/classes/java/main/com/acme");
            fs::create_dir_all(&pkg)?;
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                fs::write(pkg.join("Broken.class"), &fresh_bytes)?;
            } else {
                symlink(pkg.join("does-not-exist.class"), pkg.join("Broken.class"))?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(broken_report.verdict, IcVerdict::Inconclusive);
        assert_eq!(broken_report.total_findings, 0);
        assert!(
            broken_report
                .scan_errors
                .iter()
                .any(|e| e.contains("Broken.class")),
            "{:?}",
            broken_report.scan_errors
        );

        // 5. Directory symlink cycles (self-ancestor and mutual A<->B) terminate safely with
        //    explicit cycle scan errors while still comparing sibling classes.
        let cycle_report = verify_incremental_compilation_with(&esc_cfg, |inv| {
            let pkg = inv.work_dir.join("build/classes/java/main/com/acme");
            let dir_a = inv.work_dir.join("build/classes/java/main/com/a");
            let dir_b = inv.work_dir.join("build/classes/java/main/com/b");
            fs::create_dir_all(&pkg)?;
            fs::create_dir_all(&dir_a)?;
            fs::create_dir_all(&dir_b)?;
            fs::write(pkg.join("App.class"), &fresh_bytes)?;
            if !inv.args.iter().any(|a| a == "--rerun-tasks") {
                symlink(&pkg, pkg.join("loop_self"))?;
                symlink(&dir_b, dir_a.join("to_b"))?;
                symlink(&dir_a, dir_b.join("to_a"))?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(cycle_report.verdict, IcVerdict::Inconclusive);
        assert_eq!(cycle_report.exact_raw_matches, 1);
        assert!(
            cycle_report
                .scan_errors
                .iter()
                .any(|e| e.contains("symlink cycle detected")),
            "{:?}",
            cycle_report.scan_errors
        );

        // 6. Symlinked class output dir itself (`build/classes/java/main -> ../../../shared_out`)
        //    is discovered & compared when contained, and rejected when escaping the build root.
        let out_link_proj = tempdir().unwrap();
        let out_target = out_link_proj.path().join("shared_out/com/acme");
        fs::create_dir_all(&out_target).unwrap();
        fs::write(out_target.join("App.class"), &fresh_bytes).unwrap();
        fs::create_dir_all(out_link_proj.path().join("build/classes/java")).unwrap();
        symlink(
            "../../../shared_out",
            out_link_proj.path().join("build/classes/java/main"),
        )
        .unwrap();
        let out_link_cfg = VerifyIcConfig {
            project_dir: out_link_proj.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            ..Default::default()
        };
        let out_link_match = verify_incremental_compilation_with(&out_link_cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let clean_main = inv.work_dir.join("build/classes/java/main/com/acme");
                fs::create_dir_all(&clean_main)?;
                fs::write(clean_main.join("App.class"), &fresh_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(out_link_match.verdict, IcVerdict::Match, "{out_link_match:?}");
        assert_eq!(out_link_match.classes_compared, 1);

        let esc_dir_inc = tempdir().unwrap();
        let esc_dir_clean = tempdir().unwrap();
        fs::create_dir_all(esc_dir_inc.path().join("build/classes/java")).unwrap();
        symlink(
            outside.path().join("ext_pkg"),
            esc_dir_inc.path().join("build/classes/java/main"),
        )
        .unwrap();
        fs::create_dir_all(esc_dir_clean.path().join("build/classes/java/main")).unwrap();
        fs::write(
            esc_dir_clean.path().join("build/classes/java/main/Ext.class"),
            &fresh_bytes,
        )
        .unwrap();
        let esc_dir_summary =
            compare_compiled_trees(esc_dir_inc.path(), esc_dir_clean.path(), &[], 16).unwrap();
        assert_eq!(esc_dir_summary.total_findings, 0, "{esc_dir_summary:?}");
        assert!(
            esc_dir_summary
                .scan_errors
                .iter()
                .any(|e| e.contains("outside build root")),
            "{:?}",
            esc_dir_summary.scan_errors
        );
    }

    #[test]
    fn ab_stat_01_parse_gradle_settings_layout_handles_non_ascii_without_panicking() {
        let proj = tempdir().unwrap();
        fs::write(
            proj.path().join("settings.gradle.kts"),
            concat!(
                "val café = \"app\"\n",
                "include(café)\n",
                "val 日本語 = \"ignored\"\n",
                "include(\":modules:café-lib\", \":app\")\n",
                "project(\":modules:café-lib\").projectDir = file(\"custom/café\")\n",
            ),
        )
        .unwrap();

        let layout = parse_gradle_settings_layout(proj.path());
        assert!(layout.has_settings_file);
        assert_eq!(
            layout.project_to_dir.get(&vec!["app".to_string()]),
            Some(&vec!["app".to_string()])
        );
        assert_eq!(
            layout
                .project_to_dir
                .get(&vec!["modules".to_string(), "café-lib".to_string()]),
            Some(&vec!["custom".to_string(), "café".to_string()])
        );
    }

    #[test]
    fn ac_stat_02_discovers_projects_under_src_or_dot_rewind_and_flags_uninspectable_targets() {
        let app_bytes = build_sample_class(false, 10, 42, "app", "()V", &[], None);
        let engine_bytes = build_sample_class(false, 10, 43, "engine", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        // 1. `project(':engine').projectDir = file('src/engine')` and `project(':rev').projectDir = file('.rewind-custom/rev')`
        //    must be discovered before generic `src` / `.rewind` pruning, while unmapped `src/main/build/classes/...`
        //    and `src/engine/src/main/build/classes/...` stay ignored.
        let proj = tempdir().unwrap();
        fs::write(
            proj.path().join("settings.gradle"),
            "include ':app', ':engine', ':rev'\n\
             project(':engine').projectDir = file('src/engine')\n\
             project(':rev').projectDir = file('.rewind-custom/rev')\n",
        )
        .unwrap();
        fs::create_dir_all(proj.path().join("app/build/classes/java/main/com/acme")).unwrap();
        fs::write(proj.path().join("app/build.gradle"), "// app\n").unwrap();
        fs::create_dir_all(proj.path().join("src/engine/build/classes/java/main/com/acme")).unwrap();
        fs::create_dir_all(proj.path().join("src/engine/src/main/build/classes/java/main/com/acme")).unwrap();
        fs::create_dir_all(proj.path().join("src/main/build/classes/java/main/com/acme")).unwrap();
        fs::create_dir_all(proj.path().join(".rewind-custom/rev/build/classes/java/main/com/acme")).unwrap();
        fs::create_dir_all(proj.path().join(".rewind/ignored/build/classes/java/main/com/acme")).unwrap();

        fs::write(proj.path().join("app/build/classes/java/main/com/acme/App.class"), &app_bytes).unwrap();
        fs::write(
            proj.path().join("src/engine/build/classes/java/main/com/acme/Engine.class"),
            &stale_bytes,
        )
        .unwrap();
        fs::write(
            proj.path().join("src/engine/src/main/build/classes/java/main/com/acme/IgnoredSrc.class"),
            &stale_bytes,
        )
        .unwrap();
        fs::write(
            proj.path().join("src/main/build/classes/java/main/com/acme/IgnoredRootSrc.class"),
            &stale_bytes,
        )
        .unwrap();
        fs::write(
            proj.path().join(".rewind-custom/rev/build/classes/java/main/com/acme/Rev.class"),
            &engine_bytes,
        )
        .unwrap();
        fs::write(
            proj.path().join(".rewind/ignored/build/classes/java/main/com/acme/Internal.class"),
            &stale_bytes,
        )
        .unwrap();

        let discovered = discover_compiled_class_dirs(proj.path());
        assert_eq!(
            discovered,
            vec![
                PathBuf::from(".rewind-custom/rev/build/classes/java/main"),
                PathBuf::from("app/build/classes/java/main"),
                PathBuf::from("src/engine/build/classes/java/main"),
            ]
        );

        let cfg = VerifyIcConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![
                ":app:compileJava".to_string(),
                ":engine:compileJava".to_string(),
                ":rev:compileJava".to_string(),
            ],
            ..Default::default()
        };
        let rep_div = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                for (rel, bytes) in [
                    ("app/build/classes/java/main/com/acme/App.class", &app_bytes),
                    ("src/engine/build/classes/java/main/com/acme/Engine.class", &engine_bytes),
                    (".rewind-custom/rev/build/classes/java/main/com/acme/Rev.class", &engine_bytes),
                ] {
                    let p = inv.work_dir.join(rel);
                    fs::create_dir_all(p.parent().unwrap())?;
                    fs::write(p, bytes)?;
                }
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :engine:compileJava\n> Task :rev:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_div.verdict, IcVerdict::Diverged, "{rep_div:?}");
        assert_eq!(rep_div.total_findings, 1);
        assert_eq!(
            rep_div.findings[0].relative_class_path,
            "src/engine/build/classes/java/main/com/acme/Engine.class"
        );

        // Fix incremental `Engine.class` to match clean -> IcVerdict::Match across all 3 projects.
        fs::write(
            proj.path().join("src/engine/build/classes/java/main/com/acme/Engine.class"),
            &engine_bytes,
        )
        .unwrap();
        let rep_match = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                for (rel, bytes) in [
                    ("app/build/classes/java/main/com/acme/App.class", &app_bytes),
                    ("src/engine/build/classes/java/main/com/acme/Engine.class", &engine_bytes),
                    (".rewind-custom/rev/build/classes/java/main/com/acme/Rev.class", &engine_bytes),
                ] {
                    let p = inv.work_dir.join(rel);
                    fs::create_dir_all(p.parent().unwrap())?;
                    fs::write(p, bytes)?;
                }
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :engine:compileJava\n> Task :rev:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_match.verdict, IcVerdict::Match, "{rep_match:?}");
        assert_eq!(rep_match.classes_compared, 3);

        // 2. Known target project with custom `buildDir` (executed `:engine:compileJava` but no
        //    class dir under `src/engine/build/classes`) must return Inconclusive rather than Match.
        let proj_custom_bd = tempdir().unwrap();
        fs::write(
            proj_custom_bd.path().join("settings.gradle"),
            "include ':app', ':engine'\nproject(':engine').projectDir = file('src/engine')\n",
        )
        .unwrap();
        fs::create_dir_all(proj_custom_bd.path().join("app/build/classes/java/main/com/acme")).unwrap();
        fs::create_dir_all(proj_custom_bd.path().join("src/engine")).unwrap();
        fs::write(
            proj_custom_bd
                .path()
                .join("app/build/classes/java/main/com/acme/App.class"),
            &app_bytes,
        )
        .unwrap();
        let cfg_custom_bd = VerifyIcConfig {
            project_dir: proj_custom_bd.path().to_path_buf(),
            tasks: vec![":app:compileJava".to_string(), ":engine:compileJava".to_string()],
            ..Default::default()
        };
        let rep_custom_bd = verify_incremental_compilation_with(&cfg_custom_bd, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let p = inv.work_dir.join("app/build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &app_bytes)?;
                let custom = inv.work_dir.join("out/engine/classes/java/main/com/acme/Engine.class");
                fs::create_dir_all(custom.parent().unwrap())?;
                fs::write(custom, &engine_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :engine:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_custom_bd.verdict, IcVerdict::Inconclusive, "{rep_custom_bd:?}");
        assert!(!rep_custom_bd.clean_matches_incremental);
        assert!(
            rep_custom_bd.verdict_reason.contains(":engine"),
            "{}",
            rep_custom_bd.verdict_reason
        );

        // 3. Known target project whose `projectDir` resolves outside workspace (`../outside-engine`)
        //    must return Inconclusive rather than Match even when `:app` matches.
        let proj_outside = tempdir().unwrap();
        fs::write(
            proj_outside.path().join("settings.gradle"),
            "include ':app', ':engine'\nproject(':engine').projectDir = file('../outside-engine')\n",
        )
        .unwrap();
        fs::create_dir_all(proj_outside.path().join("app/build/classes/java/main/com/acme")).unwrap();
        fs::write(
            proj_outside
                .path()
                .join("app/build/classes/java/main/com/acme/App.class"),
            &app_bytes,
        )
        .unwrap();
        let cfg_outside = VerifyIcConfig {
            project_dir: proj_outside.path().to_path_buf(),
            tasks: vec![":app:compileJava".to_string(), ":engine:compileJava".to_string()],
            ..Default::default()
        };
        let rep_outside = verify_incremental_compilation_with(&cfg_outside, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let p = inv.work_dir.join("app/build/classes/java/main/com/acme/App.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &app_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :engine:compileJava NO-SOURCE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_outside.verdict, IcVerdict::Inconclusive, "{rep_outside:?}");
        assert!(
            rep_outside.verdict_reason.contains(":engine"),
            "{}",
            rep_outside.verdict_reason
        );
    }

    #[cfg(unix)]
    #[test]
    fn ac_stat_05_verify_ic_preserves_regular_bazel_files_and_dirs() {
        use std::os::unix::fs::symlink;

        let fresh_bytes = build_sample_class(false, 10, 42, "fresh", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        let proj = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::create_dir_all(outside.path().join("bazel-external")).unwrap();
        symlink(outside.path().join("bazel-external"), proj.path().join("bazel-bin")).unwrap();

        fs::write(
            proj.path().join("settings.gradle"),
            "include ':bazel-integration'\n",
        )
        .unwrap();
        fs::write(proj.path().join("bazel-config.properties"), "mode=strict\n").unwrap();
        fs::create_dir_all(
            proj.path()
                .join("bazel-integration/build/classes/java/main/com/acme"),
        )
        .unwrap();
        fs::write(
            proj.path()
                .join("bazel-integration/build/classes/java/main/com/acme/It.class"),
            &stale_bytes,
        )
        .unwrap();

        let cfg = VerifyIcConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":bazel-integration:compileJava".to_string()],
            ..Default::default()
        };
        let rep = verify_incremental_compilation_with(&cfg, |inv| {
            // Both inc and clean workspaces must preserve `bazel-config.properties` and
            // `bazel-integration/`, while skipping `bazel-bin` convenience symlink.
            assert!(inv.work_dir.join("bazel-config.properties").is_file());
            assert!(inv.work_dir.join("bazel-integration").is_dir());
            assert!(!inv.work_dir.join("bazel-bin").exists());
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let p = inv
                    .work_dir
                    .join("bazel-integration/build/classes/java/main/com/acme/It.class");
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(p, &fresh_bytes)?;
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :bazel-integration:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep.verdict, IcVerdict::Diverged, "{rep:?}");
        assert_eq!(
            rep.findings[0].relative_class_path,
            "bazel-integration/build/classes/java/main/com/acme/It.class"
        );
    }

    #[test]
    fn ad_stat_01_tracks_inspection_coverage_per_executed_compiler_task_and_runtime_dests() {
        let main_bytes = build_sample_class(false, 10, 42, "main", "()V", &[], None);
        let test_bytes = build_sample_class(false, 10, 43, "test", "()V", &[], None);

        let write_class = |base: &Path, rel: &str, bytes: &[u8]| {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        };
        let extract_init_targets = |inv: &GradleInvocation| -> Option<(PathBuf, PathBuf)> {
            let pos = inv.args.iter().position(|a| a == "--init-script")?;
            let script = fs::read_to_string(&inv.args[pos + 1]).unwrap();
            let root_marker = "new File(isRoot ? '";
            let r_start = script.find(root_marker).unwrap() + root_marker.len();
            let r_end = script[r_start..].find('\'').unwrap() + r_start;
            let dest_marker = "def destTarget = new File('";
            let d_start = script.find(dest_marker).unwrap() + dest_marker.len();
            let d_end = script[d_start..].find('\'').unwrap() + d_start;
            Some((
                PathBuf::from(&script[r_start..r_end]),
                PathBuf::from(&script[d_start..d_end]),
            ))
        };

        // Setup `:app` with compiled `main` classes.
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle"), "include ':app'\n").unwrap();
        fs::write(proj.path().join("app/build.gradle"), "// app\n").unwrap_or_else(|_| {
            fs::create_dir_all(proj.path().join("app")).unwrap();
            fs::write(proj.path().join("app/build.gradle"), "// app\n").unwrap();
        });
        write_class(
            proj.path(),
            "app/build/classes/java/main/com/acme/App.class",
            &main_bytes,
        );

        // 1. Even WITHOUT runtime task_dests, `:app:compileJava` must NOT satisfy an executed
        //    `:app:compileTestJava` whose output cannot be inspected (`Inconclusive`, mentioning `:app:compileTestJava`).
        let cfg = VerifyIcConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![
                ":app:compileJava".to_string(),
                ":app:compileTestJava".to_string(),
            ],
            ..Default::default()
        };
        let rep_missing_test = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/main/com/acme/App.class",
                    &main_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :app:compileTestJava\nBUILD SUCCESSFUL\n"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_missing_test.verdict, IcVerdict::Inconclusive, "{rep_missing_test:?}");
        assert!(!rep_missing_test.clean_matches_incremental);
        assert!(
            rep_missing_test.verdict_reason.contains(":app:compileTestJava"),
            "{}",
            rep_missing_test.verdict_reason
        );

        // 2. When `:app:compileTestJava` is `NO-SOURCE` (project has no test sources), `:app:compileJava`
        //    alone IS sufficient -> `IcVerdict::Match`.
        let rep_no_source_test = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/main/com/acme/App.class",
                    &main_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout:
                    "> Task :app:compileJava\n> Task :app:compileTestJava NO-SOURCE\nBUILD SUCCESSFUL\n"
                        .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_no_source_test.verdict, IcVerdict::Match, "{rep_no_source_test:?}");

        // 3. When runtime task_dests from init script reports `:app:compileTestJava` writing to
        //    a custom output dir (`app/custom-test-classes`), even if stale `app/build/classes/java/test`
        //    exists matching clean, uninspectable custom destination MUST return `Inconclusive`.
        write_class(
            proj.path(),
            "app/build/classes/java/test/com/acme/LegacyTest.class",
            &test_bytes,
        );
        let rep_custom_test_dest = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let (root_out, dests_out) = extract_init_targets(inv).unwrap();
                fs::create_dir_all(root_out.parent().unwrap()).unwrap();
                fs::write(
                    root_out,
                    format!(
                        ":\t{}\n:app\t{}\n",
                        inv.work_dir.display(),
                        inv.work_dir.join("app").display()
                    ),
                )
                .unwrap();
                fs::write(
                    dests_out,
                    format!(
                        ":app:compileJava\t{}\t1\n:app:compileTestJava\t{}\t1\n",
                        inv.work_dir.join("app/build/classes/java/main").display(),
                        inv.work_dir.join("app/custom-test-classes").display()
                    ),
                )
                .unwrap();
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/main/com/acme/App.class",
                    &main_bytes,
                );
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/test/com/acme/LegacyTest.class",
                    &test_bytes,
                );
                write_class(
                    &inv.work_dir,
                    "app/custom-test-classes/com/acme/RealTest.class",
                    &test_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :app:compileTestJava\nBUILD SUCCESSFUL\n"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(
            rep_custom_test_dest.verdict,
            IcVerdict::Inconclusive,
            "{rep_custom_test_dest:?}"
        );
        assert!(
            rep_custom_test_dest
                .verdict_reason
                .contains(":app:compileTestJava")
                && rep_custom_test_dest
                    .verdict_reason
                    .contains("app/custom-test-classes"),
            "{}",
            rep_custom_test_dest.verdict_reason
        );

        // 4. When `:app:compileTestJava` outputs to a discovered `app/build/classes/java/test` dir
        //    and runtime task_dests confirms both tasks' output dirs are inspected -> `IcVerdict::Match`.
        let rep_both_inspected = verify_incremental_compilation_with(&cfg, |inv| {
            if inv.args.iter().any(|a| a == "--rerun-tasks") {
                let (root_out, dests_out) = extract_init_targets(inv).unwrap();
                fs::create_dir_all(root_out.parent().unwrap()).unwrap();
                fs::write(
                    root_out,
                    format!(
                        ":\t{}\n:app\t{}\n",
                        inv.work_dir.display(),
                        inv.work_dir.join("app").display()
                    ),
                )
                .unwrap();
                fs::write(
                    dests_out,
                    format!(
                        ":app:compileJava\t{}\t1\n:app:compileTestJava\t{}\t1\n",
                        inv.work_dir.join("app/build/classes/java/main").display(),
                        inv.work_dir.join("app/build/classes/java/test").display()
                    ),
                )
                .unwrap();
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/main/com/acme/App.class",
                    &main_bytes,
                );
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/test/com/acme/LegacyTest.class",
                    &test_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\n> Task :app:compileTestJava\nBUILD SUCCESSFUL\n"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(
            rep_both_inspected.verdict,
            IcVerdict::Match,
            "{rep_both_inspected:?}"
        );
        assert_eq!(rep_both_inspected.classes_compared, 2);

        // 5. Generated init script contains both `settingsEvaluated` (`new File(isRoot ? '`) and
        //    `taskGraph.whenReady` destination capture for `AbstractCompile` / `KotlinCompile`.
        let script = build_ic_project_dirs_init_script(
            Path::new("/tmp/root.txt"),
            Path::new("/tmp/nested.txt"),
            Path::new("/tmp/dests.txt"),
        );
        assert!(script.contains("new File(isRoot ? '/tmp/root.txt' : '/tmp/nested.txt')"));
        assert!(script.contains("gradle.taskGraph.whenReady"));
        assert!(script.contains("AbstractCompile"));
        assert!(script.contains("KotlinCompile"));
        assert!(script.contains("/tmp/dests.txt"));
    }

    #[test]
    fn ae_stat_04_empty_record_and_non_record_never_collide() {
        let mut non_record = TestClassBuilder::new();
        non_record.major_version = 61;
        non_record.access_flags = 0x0031; // ACC_PUBLIC | ACC_FINAL | ACC_SUPER
        let u_this = non_record.add_utf8("com/acme/EmptyLike");
        let u_super = non_record.add_utf8("java/lang/Record");
        non_record.this_class_idx = non_record.add_class(u_this);
        non_record.super_class_idx = non_record.add_class(u_super);
        let non_record_bytes = non_record.build();

        let mut empty_record = TestClassBuilder::new();
        empty_record.major_version = 61;
        empty_record.access_flags = 0x0031;
        let u_this_2 = empty_record.add_utf8("com/acme/EmptyLike");
        let u_super_2 = empty_record.add_utf8("java/lang/Record");
        let u_record = empty_record.add_utf8("Record");
        empty_record.this_class_idx = empty_record.add_class(u_this_2);
        empty_record.super_class_idx = empty_record.add_class(u_super_2);
        empty_record
            .class_attrs
            .push((u_record, 0u16.to_be_bytes().to_vec()));
        let empty_record_bytes = empty_record.build();

        let non_record_fp = fingerprint_class_bytes(&non_record_bytes).unwrap();
        let empty_record_fp = fingerprint_class_bytes(&empty_record_bytes).unwrap();

        assert_eq!(non_record_fp.record_components, None);
        assert_eq!(empty_record_fp.record_components, Some(Vec::new()));
        assert_ne!(non_record_fp.abi_sha256, empty_record_fp.abi_sha256);

        let diff = compare_class_fingerprints(
            "EmptyLike.class",
            "java",
            &non_record_fp,
            &empty_record_fp,
        )
        .expect("absent Record attribute vs zero-component Record attribute must diverge");
        assert_eq!(diff.kind, IcDiscrepancyKind::AbiMismatch);
        assert!(
            diff.details
                .iter()
                .any(|d| d.contains("Record components differ")),
            "{:?}",
            diff.details
        );

        let inc_dir = tempdir().unwrap();
        let clean_dir = tempdir().unwrap();
        let rel = "build/classes/java/main/com/acme/EmptyLike.class";
        fs::create_dir_all(inc_dir.path().join(rel).parent().unwrap()).unwrap();
        fs::create_dir_all(clean_dir.path().join(rel).parent().unwrap()).unwrap();
        fs::write(inc_dir.path().join(rel), &non_record_bytes).unwrap();
        fs::write(clean_dir.path().join(rel), &empty_record_bytes).unwrap();
        let tree_cmp =
            compare_compiled_trees(inc_dir.path(), clean_dir.path(), &[], 16).unwrap();
        assert_eq!(tree_cmp.total_findings, 1);
        assert_eq!(tree_cmp.findings[0].kind, IcDiscrepancyKind::AbiMismatch);
    }

    #[test]
    fn ae_stat_03_reconciles_runtime_task_dests_and_outcomes_across_both_invocations() {
        let app_bytes = build_sample_class(false, 10, 42, "main", "()V", &[], None);
        let stale_bytes = build_sample_class(false, 10, 99, "stale", "()V", &[], None);

        let extract_init_targets = |inv: &GradleInvocation| -> Option<(PathBuf, PathBuf)> {
            let pos = inv.args.iter().position(|a| a == "--init-script")?;
            let script = fs::read_to_string(&inv.args[pos + 1]).unwrap();
            let root_marker = "new File(isRoot ? '";
            let r_start = script.find(root_marker).unwrap() + root_marker.len();
            let r_end = script[r_start..].find('\'').unwrap() + r_start;
            let dest_marker = "def destTarget = new File('";
            let d_start = script.find(dest_marker).unwrap() + dest_marker.len();
            let d_end = script[d_start..].find('\'').unwrap() + d_start;
            Some((
                PathBuf::from(&script[r_start..r_end]),
                PathBuf::from(&script[d_start..d_end]),
            ))
        };
        let write_class = |base: &Path, rel: &str, bytes: &[u8]| {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        };

        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle"), "include ':app'\n").unwrap();
        fs::create_dir_all(proj.path().join("app")).unwrap();
        fs::write(proj.path().join("app/build.gradle"), "// app\n").unwrap();
        let cfg = VerifyIcConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app:compileJava".to_string()],
            ..Default::default()
        };

        // 1. Incremental invocation MUST receive `--init-script` without `--rerun-tasks`.
        //    When both invocations agree on custom destination `app/custom-classes`, classes are
        //    compared there (detecting drift and matching cleanly).
        write_class(
            proj.path(),
            "app/custom-classes/com/acme/App.class",
            &stale_bytes,
        );
        let rep_custom_diverged = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv)
                .expect("both incremental and clean runs must receive --init-script");
            fs::create_dir_all(root_out.parent().unwrap())?;
            fs::write(
                root_out,
                format!(
                    ":\t{}\n:app\t{}\n",
                    inv.work_dir.display(),
                    inv.work_dir.join("app").display()
                ),
            )?;
            fs::write(
                dests_out,
                format!(
                    ":app:compileJava\t{}\t1\n",
                    inv.work_dir.join("app/custom-classes").display()
                ),
            )?;
            let clean_run = inv.args.iter().any(|a| a == "--rerun-tasks");
            if clean_run {
                write_class(
                    &inv.work_dir,
                    "app/custom-classes/com/acme/App.class",
                    &app_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: if clean_run {
                    "> Task :app:compileJava\nBUILD SUCCESSFUL\n"
                } else {
                    "> Task :app:compileJava UP-TO-DATE\nBUILD SUCCESSFUL\n"
                }
                .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_custom_diverged.verdict, IcVerdict::Diverged);
        assert_eq!(
            rep_custom_diverged.findings[0].relative_class_path,
            "app/custom-classes/com/acme/App.class"
        );

        write_class(
            proj.path(),
            "app/custom-classes/com/acme/App.class",
            &app_bytes,
        );
        let rep_custom_match = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv).unwrap();
            fs::create_dir_all(root_out.parent().unwrap())?;
            fs::write(
                root_out,
                format!(
                    ":\t{}\n:app\t{}\n",
                    inv.work_dir.display(),
                    inv.work_dir.join("app").display()
                ),
            )?;
            fs::write(
                dests_out,
                format!(
                    ":app:compileJava\t{}\t1\n",
                    inv.work_dir.join("app/custom-classes").display()
                ),
            )?;
            let clean_run = inv.args.iter().any(|a| a == "--rerun-tasks");
            if clean_run {
                write_class(
                    &inv.work_dir,
                    "app/custom-classes/com/acme/App.class",
                    &app_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: if clean_run {
                    "> Task :app:compileJava\nBUILD SUCCESSFUL\n"
                } else {
                    "> Task :app:compileJava UP-TO-DATE\nBUILD SUCCESSFUL\n"
                }
                .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_custom_match.verdict, IcVerdict::Match);
        assert_eq!(rep_custom_match.classes_compared, 1);

        // 2. Divergent runtime task destinations (`inc-classes` vs `clean-classes`) -> Inconclusive.
        write_class(
            proj.path(),
            "app/inc-classes/com/acme/App.class",
            &app_bytes,
        );
        let rep_dest_diverge = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv).unwrap();
            fs::create_dir_all(root_out.parent().unwrap())?;
            fs::write(
                root_out,
                format!(
                    ":\t{}\n:app\t{}\n",
                    inv.work_dir.display(),
                    inv.work_dir.join("app").display()
                ),
            )?;
            let clean_run = inv.args.iter().any(|a| a == "--rerun-tasks");
            let dest_rel = if clean_run {
                write_class(
                    &inv.work_dir,
                    "app/clean-classes/com/acme/App.class",
                    &app_bytes,
                );
                "app/clean-classes"
            } else {
                "app/inc-classes"
            };
            fs::write(
                dests_out,
                format!(":app:compileJava\t{}\t1\n", inv.work_dir.join(dest_rel).display()),
            )?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_dest_diverge.verdict, IcVerdict::Inconclusive);
        assert!(!rep_dest_diverge.clean_matches_incremental);
        assert!(
            rep_dest_diverge.verdict_reason.contains("app/inc-classes")
                && rep_dest_diverge.verdict_reason.contains("app/clean-classes"),
            "{}",
            rep_dest_diverge.verdict_reason
        );

        // 3. Divergent runtime project layouts -> Inconclusive.
        let rep_proj_diverge = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv).unwrap();
            fs::create_dir_all(root_out.parent().unwrap())?;
            let clean_run = inv.args.iter().any(|a| a == "--rerun-tasks");
            let app_dir = if clean_run { "app-clean" } else { "app" };
            fs::create_dir_all(inv.work_dir.join(app_dir))?;
            fs::write(
                root_out,
                format!(
                    ":\t{}\n:app\t{}\n",
                    inv.work_dir.display(),
                    inv.work_dir.join(app_dir).display()
                ),
            )?;
            fs::write(
                dests_out,
                format!(
                    ":app:compileJava\t{}\t1\n",
                    inv.work_dir.join("app/build/classes/java/main").display()
                ),
            )?;
            if clean_run {
                write_class(
                    &inv.work_dir,
                    "app/build/classes/java/main/com/acme/App.class",
                    &app_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :app:compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_proj_diverge.verdict, IcVerdict::Inconclusive);
        assert!(
            rep_proj_diverge.verdict_reason.contains(":app")
                && rep_proj_diverge.verdict_reason.contains("app-clean"),
            "{}",
            rep_proj_diverge.verdict_reason
        );

        // 4. Divergent task outcomes (incremental executed / UP-TO-DATE while clean NO-SOURCE) -> Inconclusive.
        write_class(
            proj.path(),
            "app/build/classes/java/main/com/acme/App.class",
            &app_bytes,
        );
        let rep_outcome_diverge = verify_incremental_compilation_with(&cfg, |inv| {
            let clean_run = inv.args.iter().any(|a| a == "--rerun-tasks");
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: if clean_run {
                    "> Task :app:compileJava NO-SOURCE\nBUILD SUCCESSFUL\n"
                } else {
                    "> Task :app:compileJava\nBUILD SUCCESSFUL\n"
                }
                .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(rep_outcome_diverge.verdict, IcVerdict::Inconclusive);
        assert!(
            rep_outcome_diverge
                .verdict_reason
                .contains(":app:compileJava")
                && rep_outcome_diverge.verdict_reason.contains("NO-SOURCE"),
            "{}",
            rep_outcome_diverge.verdict_reason
        );
    }

    #[test]
    fn af_stat_01_excludes_incremental_custom_compiler_dests_before_clean_copy() {
        let current_bytes = build_sample_class(false, 10, 42, "current", "()V", &[], None);
        let stale_deleted_bytes =
            build_sample_class(false, 10, 99, "deletedMethod", "()V", &[], None);

        let extract_init_targets = |inv: &GradleInvocation| -> Option<(PathBuf, PathBuf)> {
            let pos = inv.args.iter().position(|a| a == "--init-script")?;
            let script = fs::read_to_string(&inv.args[pos + 1]).unwrap();
            let root_marker = "new File(isRoot ? '";
            let r_start = script.find(root_marker).unwrap() + root_marker.len();
            let r_end = script[r_start..].find('\'').unwrap() + r_start;
            let dest_marker = "def destTarget = new File('";
            let d_start = script.find(dest_marker).unwrap() + dest_marker.len();
            let d_end = script[d_start..].find('\'').unwrap() + d_start;
            Some((
                PathBuf::from(&script[r_start..r_end]),
                PathBuf::from(&script[d_start..d_end]),
            ))
        };
        let write_class = |base: &Path, rel: &str, bytes: &[u8]| {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        };

        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle"), "rootProject.name = 'af01'\n").unwrap();
        fs::write(proj.path().join("build.gradle"), "// custom compiler dest\n").unwrap();
        // Pre-existing classes in custom non-`build/` destination `out/generated-classes`,
        // including an orphaned class `Deleted.class` left behind by incremental compilation.
        write_class(
            proj.path(),
            "out/generated-classes/com/acme/Current.class",
            &current_bytes,
        );
        write_class(
            proj.path(),
            "out/generated-classes/com/acme/Deleted.class",
            &stale_deleted_bytes,
        );

        let cfg = VerifyIcConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            ..Default::default()
        };

        // 1. Incremental run outputs `out/generated-classes` (including stale `Deleted.class`).
        //    Clean copy MUST exclude `out/generated-classes` before running clean `:compileJava`
        //    so `Deleted.class` is NOT inherited into clean workspace and Diverged is reported!
        let report = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv).unwrap();
            fs::create_dir_all(root_out.parent().unwrap())?;
            fs::write(root_out, format!(":\t{}\n", inv.work_dir.display()))?;
            fs::write(
                dests_out,
                format!(
                    ":compileJava\t{}\t1\n",
                    inv.work_dir.join("out/generated-classes").display()
                ),
            )?;
            let is_clean = inv.args.iter().any(|a| a == "--rerun-tasks");
            if is_clean {
                assert!(
                    !inv.work_dir.join("out/generated-classes").exists(),
                    "clean workspace copy must exclude incremental custom compiler dest out/generated-classes"
                );
                write_class(
                    &inv.work_dir,
                    "out/generated-classes/com/acme/Current.class",
                    &current_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert_eq!(report.verdict, IcVerdict::Diverged, "{report:?}");
        assert!(!report.clean_matches_incremental);
        assert_eq!(
            report.findings[0].relative_class_path,
            "out/generated-classes/com/acme/Deleted.class"
        );

        // 2. When incremental also only has `Current.class`, excluding `out/generated-classes` from
        //    clean copy and reconciling independently captured clean metadata passes Match cleanly.
        fs::remove_file(proj.path().join("out/generated-classes/com/acme/Deleted.class")).unwrap();
        let clean_match = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv).unwrap();
            fs::create_dir_all(root_out.parent().unwrap())?;
            fs::write(root_out, format!(":\t{}\n", inv.work_dir.display()))?;
            fs::write(
                dests_out,
                format!(
                    ":compileJava\t{}\t1\n",
                    inv.work_dir.join("out/generated-classes").display()
                ),
            )?;
            let is_clean = inv.args.iter().any(|a| a == "--rerun-tasks");
            if is_clean {
                assert!(!inv.work_dir.join("out/generated-classes").exists());
                write_class(
                    &inv.work_dir,
                    "out/generated-classes/com/acme/Current.class",
                    &current_bytes,
                );
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(clean_match.verdict, IcVerdict::Match, "{clean_match:?}");

        // 3. When incremental destination was `out/generated-classes` and clean destination
        //    diverges to `out/clean-classes`, clean copy still excluded `out/generated-classes`
        //    AND independent clean reconciliation still flags Inconclusive.
        let diverged_dests = verify_incremental_compilation_with(&cfg, |inv| {
            let (root_out, dests_out) = extract_init_targets(inv).unwrap();
            fs::create_dir_all(root_out.parent().unwrap())?;
            fs::write(root_out, format!(":\t{}\n", inv.work_dir.display()))?;
            let is_clean = inv.args.iter().any(|a| a == "--rerun-tasks");
            let dest_rel = if is_clean {
                assert!(!inv.work_dir.join("out/generated-classes").exists());
                write_class(
                    &inv.work_dir,
                    "out/clean-classes/com/acme/Current.class",
                    &current_bytes,
                );
                "out/clean-classes"
            } else {
                "out/generated-classes"
            };
            fs::write(
                dests_out,
                format!(":compileJava\t{}\t1\n", inv.work_dir.join(dest_rel).display()),
            )?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(diverged_dests.verdict, IcVerdict::Inconclusive);
        assert!(diverged_dests.verdict_reason.contains("out/generated-classes"));
        assert!(diverged_dests.verdict_reason.contains("out/clean-classes"));
    }

    #[cfg(unix)]
    #[test]
    fn ag_stat_06_non_utf8_class_paths_do_not_collide_in_comparison_map() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        // 1. Key construction & blocked-prefix checks preserve raw OsStr bytes without lossy collisions
        //    (verifiable on every Unix host, including APFS where raw non-UTF-8 disk files return EILSEQ).
        let dir_rel = PathBuf::from("build/classes/java/main");
        let k_80 = join_rel_class_path(&dir_rel, Path::new(OsStr::from_bytes(b"pkg/Cls\x80.class")));
        let k_81 = join_rel_class_path(&dir_rel, Path::new(OsStr::from_bytes(b"pkg/Cls\x81.class")));
        let k_fffd = join_rel_class_path(&dir_rel, Path::new("pkg/Cls\u{FFFD}.class"));
        assert_ne!(k_80, k_81);
        assert_ne!(k_80, k_fffd);
        assert_ne!(k_81, k_fffd);

        // Lossy conversion used only for display strings collapses them as expected, proving identity
        // must remain in PathBuf.
        assert_eq!(to_posix_path(&k_80), to_posix_path(&k_81));
        assert_eq!(to_posix_path(&k_80), to_posix_path(&k_fffd));

        let blocked_dir_80 = join_rel_class_path(&dir_rel, Path::new(OsStr::from_bytes(b"sub_\x80")));
        let mut blocked_set = BTreeSet::new();
        blocked_set.insert(blocked_dir_80.clone());
        let inside_80 = blocked_dir_80.join("A.class");
        let inside_81 =
            join_rel_class_path(&dir_rel, Path::new(OsStr::from_bytes(b"sub_\x81/A.class")));
        assert!(is_blocked_rel_path(&inside_80, &blocked_set));
        assert!(
            !is_blocked_rel_path(&inside_81, &blocked_set),
            "blocking a non-UTF-8 directory must not match a distinct non-UTF-8 sibling directory"
        );

        // 2. End-to-end `compare_compiled_trees` when the filesystem permits raw non-UTF-8 filenames
        //    (Linux tmpfs/ext4): both non-UTF-8 classes are compared independently, and blocked sibling
        //    filtering stays exact.
        let tmp = tempdir().unwrap();
        let inc_root = tmp.path().join("inc");
        let clean_root = tmp.path().join("clean");
        let inc_classes = inc_root.join("build/classes/java/main/pkg");
        let clean_classes = clean_root.join("build/classes/java/main/pkg");
        fs::create_dir_all(&inc_classes).unwrap();
        fs::create_dir_all(&clean_classes).unwrap();

        let bytes_v1 = build_sample_class(false, 10, 42, "m1", "()V", &[], None);
        let bytes_v2 = build_sample_class(false, 10, 99, "m2", "()V", &[], None);
        let f_inc_80 = inc_classes.join(OsStr::from_bytes(b"Cls\x80.class"));
        let f_inc_81 = inc_classes.join(OsStr::from_bytes(b"Cls\x81.class"));
        if fs::write(&f_inc_80, &bytes_v1).is_ok() && fs::write(&f_inc_81, &bytes_v1).is_ok() {
            fs::write(clean_classes.join(OsStr::from_bytes(b"Cls\x80.class")), &bytes_v2).unwrap();
            fs::write(clean_classes.join(OsStr::from_bytes(b"Cls\x81.class")), &bytes_v1).unwrap();

            // Also verify blocked non-UTF-8 symlinked directory `sub_\x80` does not suppress `sub_\x81/Keep.class`.
            let outside = tmp.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            let sub_80_link = inc_root.join("build/classes/java/main").join(OsStr::from_bytes(b"sub_\x80"));
            symlink(&outside, &sub_80_link).unwrap();
            let inc_sub_81 = inc_root.join("build/classes/java/main").join(OsStr::from_bytes(b"sub_\x81"));
            let clean_sub_81 = clean_root.join("build/classes/java/main").join(OsStr::from_bytes(b"sub_\x81"));
            fs::create_dir_all(&inc_sub_81).unwrap();
            fs::create_dir_all(&clean_sub_81).unwrap();
            fs::write(inc_sub_81.join("Keep.class"), &bytes_v1).unwrap();
            fs::write(clean_sub_81.join("Keep.class"), &bytes_v1).unwrap();

            let summary = compare_compiled_trees(
                &inc_root,
                &clean_root,
                &[PathBuf::from("build/classes/java/main")],
                50,
            )
            .unwrap();
            assert_eq!(
                summary.classes_compared, 3,
                "both non-UTF-8 classes and sub_\\x81/Keep.class must be paired distinctly: {summary:?}"
            );
            assert_eq!(summary.total_findings, 1, "{summary:?}");
        }
    }

    #[test]
    fn ah_stat_06_synthetic_attribute_affects_abi_fingerprint_and_rejects_nonzero_payload() {
        fn build_class_with_synthetic(
            class_flags: u16,
            class_synth_attr: Option<&[u8]>,
            field_flags: u16,
            field_synth_attr: Option<&[u8]>,
            method_flags: u16,
            method_synth_attr: Option<&[u8]>,
        ) -> Vec<u8> {
            let mut cp: Vec<Vec<u8>> = Vec::new();
            let push_utf8 = |cp: &mut Vec<Vec<u8>>, s: &str| -> u16 {
                let mut e = vec![1u8];
                e.extend_from_slice(&(s.len() as u16).to_be_bytes());
                e.extend_from_slice(s.as_bytes());
                cp.push(e);
                cp.len() as u16
            };
            let push_class = |cp: &mut Vec<Vec<u8>>, name_idx: u16| -> u16 {
                let mut e = vec![7u8];
                e.extend_from_slice(&name_idx.to_be_bytes());
                cp.push(e);
                cp.len() as u16
            };

            let this_utf8 = push_utf8(&mut cp, "pkg/SynthTest");
            let super_utf8 = push_utf8(&mut cp, "java/lang/Object");
            let this_cls = push_class(&mut cp, this_utf8);
            let super_cls = push_class(&mut cp, super_utf8);
            let f_name = push_utf8(&mut cp, "f");
            let f_desc = push_utf8(&mut cp, "I");
            let m_name = push_utf8(&mut cp, "m");
            let m_desc = push_utf8(&mut cp, "()V");
            let synth_name = push_utf8(&mut cp, "Synthetic");

            let mut out = Vec::new();
            out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&61u16.to_be_bytes());
            out.extend_from_slice(&((cp.len() + 1) as u16).to_be_bytes());
            for item in cp {
                out.extend_from_slice(&item);
            }
            out.extend_from_slice(&class_flags.to_be_bytes());
            out.extend_from_slice(&this_cls.to_be_bytes());
            out.extend_from_slice(&super_cls.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // interfaces

            let write_attr = |buf: &mut Vec<u8>, payload: Option<&[u8]>| {
                if let Some(p) = payload {
                    buf.extend_from_slice(&1u16.to_be_bytes());
                    buf.extend_from_slice(&synth_name.to_be_bytes());
                    buf.extend_from_slice(&(p.len() as u32).to_be_bytes());
                    buf.extend_from_slice(p);
                } else {
                    buf.extend_from_slice(&0u16.to_be_bytes());
                }
            };

            // 1 field
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&field_flags.to_be_bytes());
            out.extend_from_slice(&f_name.to_be_bytes());
            out.extend_from_slice(&f_desc.to_be_bytes());
            write_attr(&mut out, field_synth_attr);

            // 1 method
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&method_flags.to_be_bytes());
            out.extend_from_slice(&m_name.to_be_bytes());
            out.extend_from_slice(&m_desc.to_be_bytes());
            write_attr(&mut out, method_synth_attr);

            // class attributes
            write_attr(&mut out, class_synth_attr);
            out
        }

        let plain = build_class_with_synthetic(0x0021, None, 0x0001, None, 0x0001, None);
        let class_synth_attr =
            build_class_with_synthetic(0x0021, Some(&[]), 0x0001, None, 0x0001, None);
        let field_synth_attr =
            build_class_with_synthetic(0x0021, None, 0x0001, Some(&[]), 0x0001, None);
        let method_synth_attr =
            build_class_with_synthetic(0x0021, None, 0x0001, None, 0x0001, Some(&[]));

        let fp_plain = fingerprint_class_bytes(&plain).unwrap();
        let fp_cls_attr = fingerprint_class_bytes(&class_synth_attr).unwrap();
        let fp_fld_attr = fingerprint_class_bytes(&field_synth_attr).unwrap();
        let fp_mth_attr = fingerprint_class_bytes(&method_synth_attr).unwrap();

        // 1. Class/field/method `Synthetic` attribute differences must NOT match `abi_sha256`
        //    and must classify as `AbiMismatch` (never `CpReorderedIdentical`).
        assert_ne!(fp_plain.abi_sha256, fp_cls_attr.abi_sha256);
        assert_ne!(fp_plain.abi_sha256, fp_fld_attr.abi_sha256);
        assert_ne!(fp_plain.abi_sha256, fp_mth_attr.abi_sha256);

        let d_cls = compare_class_fingerprints("pkg/SynthTest.class", "jvm", &fp_cls_attr, &fp_plain)
            .expect("class Synthetic attribute diff must be reported");
        assert_eq!(d_cls.kind, IcDiscrepancyKind::AbiMismatch);
        let d_fld = compare_class_fingerprints("pkg/SynthTest.class", "jvm", &fp_fld_attr, &fp_plain)
            .expect("field Synthetic attribute diff must be reported");
        assert_eq!(d_fld.kind, IcDiscrepancyKind::AbiMismatch);
        let d_mth = compare_class_fingerprints("pkg/SynthTest.class", "jvm", &fp_mth_attr, &fp_plain)
            .expect("method Synthetic attribute diff must be reported");
        assert_eq!(d_mth.kind, IcDiscrepancyKind::AbiMismatch);

        // End-to-end `compare_compiled_trees` must report Diverged (`findings.len() == 1`), not CpReorderedIdentical.
        let tmp = tempdir().unwrap();
        let inc_dir = tmp.path().join("inc");
        let clean_dir = tmp.path().join("clean");
        fs::create_dir_all(inc_dir.join("build/classes/java/main/pkg")).unwrap();
        fs::create_dir_all(clean_dir.join("build/classes/java/main/pkg")).unwrap();
        fs::write(
            inc_dir.join("build/classes/java/main/pkg/SynthTest.class"),
            &field_synth_attr,
        )
        .unwrap();
        fs::write(
            clean_dir.join("build/classes/java/main/pkg/SynthTest.class"),
            &plain,
        )
        .unwrap();
        let summary = compare_compiled_trees(
            &inc_dir,
            &clean_dir,
            &[PathBuf::from("build/classes/java/main")],
            50,
        )
        .unwrap();
        assert_eq!(summary.cp_reordered_identical_count, 0);
        assert_eq!(summary.total_findings, 1);
        assert_eq!(summary.findings[0].kind, IcDiscrepancyKind::AbiMismatch);

        // 2. Folding `Synthetic` attribute into effective `ACC_SYNTHETIC` makes flag-only and
        //    attribute-only synthetic encodings hash identically.
        let class_synth_flag =
            build_class_with_synthetic(0x1021, None, 0x0001, None, 0x0001, None);
        let field_synth_flag =
            build_class_with_synthetic(0x0021, None, 0x1001, None, 0x0001, None);
        let method_synth_flag =
            build_class_with_synthetic(0x0021, None, 0x0001, None, 0x1001, None);
        assert_eq!(
            fingerprint_class_bytes(&class_synth_flag).unwrap().abi_sha256,
            fp_cls_attr.abi_sha256
        );
        assert_eq!(
            fingerprint_class_bytes(&field_synth_flag).unwrap().abi_sha256,
            fp_fld_attr.abi_sha256
        );
        assert_eq!(
            fingerprint_class_bytes(&method_synth_flag).unwrap().abi_sha256,
            fp_mth_attr.abi_sha256
        );

        // 3. Non-zero `Synthetic` attribute payload must fail parsing at all three levels.
        for bad in [
            build_class_with_synthetic(0x0021, Some(&[1]), 0x0001, None, 0x0001, None),
            build_class_with_synthetic(0x0021, None, 0x0001, Some(&[1, 2]), 0x0001, None),
            build_class_with_synthetic(0x0021, None, 0x0001, None, 0x0001, Some(&[0])),
        ] {
            assert!(
                fingerprint_class_bytes(&bad).is_err(),
                "non-empty Synthetic attribute payload must be rejected"
            );
        }
    }
}
