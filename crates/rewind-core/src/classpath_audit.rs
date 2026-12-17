use crate::artifact_diff::read_zip_entries_with_data;
use crate::classfile::zip_scan::{collect_directory_files_with_symlinks, ResourcePathKey};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const CLASSFILE_MAGIC: u32 = 0xCAFE_BABE;
const DEFAULT_TARGET_JAVA_RELEASE: u16 = 25;

fn sha256_prefixed(data: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(data)))
}

struct ClassReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ClassReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| anyhow::anyhow!("truncated .class u8 at offset {}", self.pos))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u16(&mut self) -> Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 2)
            .ok_or_else(|| anyhow::anyhow!("truncated .class u16 at offset {}", self.pos))?;
        self.pos += 2;
        Ok(u16::from_be_bytes([slice[0], slice[1]]))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| anyhow::anyhow!("truncated .class u32 at offset {}", self.pos))?;
        self.pos += 4;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("class file length overflow"))?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| anyhow::anyhow!("truncated .class bytes at offset {}", self.pos))?;
        self.pos = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<()> {
        let _ = self.read_bytes(len)?;
        Ok(())
    }
}

fn decode_mutf8(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            out.push(b0 as char);
            i += 1;
        } else if b0 == 0xC0 {
            if i + 1 < bytes.len() && bytes[i + 1] == 0x80 {
                // MUTF-8 encodes U+0000 as 0xC0 0x80.
                out.push('\0');
                i += 2;
            } else {
                out.push(char::REPLACEMENT_CHARACTER);
                i += 1;
            }
        } else if (0xC2..=0xDF).contains(&b0) {
            if i + 1 < bytes.len() && (bytes[i + 1] & 0xC0) == 0x80 {
                let cp = (u32::from(b0 & 0x1F) << 6) | u32::from(bytes[i + 1] & 0x3F);
                out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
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
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                let unit = (u32::from(b0 & 0x0F) << 12)
                    | (u32::from(b1 & 0x3F) << 6)
                    | u32::from(b2 & 0x3F);
                if unit >= 0x0800 {
                    // JVMS §4.4.7: supplementary code points are encoded as 6-byte UTF-16
                    // surrogate pairs (ED A0..AF xx ED B0..BF xx).
                    if (0xD800..=0xDBFF).contains(&unit) && i + 5 < bytes.len() {
                        let b3 = bytes[i + 3];
                        let b4 = bytes[i + 4];
                        let b5 = bytes[i + 5];
                        if b3 == 0xED && (0xB0..=0xBF).contains(&b4) && (b5 & 0xC0) == 0x80 {
                            let low = (u32::from(b3 & 0x0F) << 12)
                                | (u32::from(b4 & 0x3F) << 6)
                                | u32::from(b5 & 0x3F);
                            let cp = 0x1_0000 + (((unit - 0xD800) << 10) | (low - 0xDC00));
                            out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
                            i += 6;
                            continue;
                        }
                    }
                    out.push(char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER));
                    i += 3;
                    continue;
                }
            }
            out.push(char::REPLACEMENT_CHARACTER);
            i += 1;
        } else if (0xF0..=0xF4).contains(&b0) {
            if i + 3 < bytes.len() {
                if let Ok(s) = std::str::from_utf8(&bytes[i..i + 4]) {
                    out.push_str(s);
                    i += 4;
                    continue;
                }
            }
            out.push(char::REPLACEMENT_CHARACTER);
            i += 1;
        } else {
            out.push(char::REPLACEMENT_CHARACTER);
            i += 1;
        }
    }
    out
}

#[derive(Clone, Debug)]
enum CpEntry {
    Unused,
    Utf8(String),
    Class(u16),
    Other,
}

/// Method or field signature extracted from a JVM `.class` file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberSignature {
    pub name: String,
    pub descriptor: String,
    pub access_flags: u16,
}

/// Parsed metadata and member ABI surface from a JVM `.class` binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedClassFile {
    pub minor_version: u16,
    pub major_version: u16,
    pub access_flags: u16,
    pub this_class: String,
    pub super_class: Option<String>,
    pub interfaces: Vec<String>,
    pub fields: Vec<MemberSignature>,
    pub methods: Vec<MemberSignature>,
}

fn resolve_utf8(cp: &[CpEntry], idx: u16) -> Result<String> {
    match cp.get(usize::from(idx)) {
        Some(CpEntry::Utf8(s)) => Ok(s.clone()),
        _ => bail!("constant pool index {idx} is not CONSTANT_Utf8"),
    }
}

fn resolve_class_name(cp: &[CpEntry], idx: u16) -> Result<String> {
    match cp.get(usize::from(idx)) {
        Some(CpEntry::Class(name_idx)) => resolve_utf8(cp, *name_idx),
        _ => bail!("constant pool index {idx} is not CONSTANT_Class"),
    }
}

fn parse_members(reader: &mut ClassReader<'_>, cp: &[CpEntry]) -> Result<Vec<MemberSignature>> {
    let count = reader.read_u16()? as usize;
    let mut members = Vec::with_capacity(count);
    for _ in 0..count {
        let access_flags = reader.read_u16()?;
        let name_idx = reader.read_u16()?;
        let desc_idx = reader.read_u16()?;
        let name = resolve_utf8(cp, name_idx)?;
        let descriptor = resolve_utf8(cp, desc_idx)?;
        let attrs_count = reader.read_u16()? as usize;
        for _ in 0..attrs_count {
            let _attr_name_idx = reader.read_u16()?;
            let attr_len = reader.read_u32()? as usize;
            reader.skip(attr_len)?;
        }
        members.push(MemberSignature {
            name,
            descriptor,
            access_flags,
        });
    }
    Ok(members)
}

/// Parse a JVM `.class` binary into [`ParsedClassFile`].
pub fn parse_class_file(bytes: &[u8]) -> Result<ParsedClassFile> {
    let mut reader = ClassReader::new(bytes);
    let magic = reader.read_u32()?;
    if magic != CLASSFILE_MAGIC {
        bail!("invalid .class magic {magic:#010x} (expected 0xCAFEBABE)");
    }

    let minor_version = reader.read_u16()?;
    let major_version = reader.read_u16()?;
    let cp_count = reader.read_u16()? as usize;
    if cp_count == 0 {
        bail!("invalid constant_pool_count=0");
    }

    let mut cp = vec![CpEntry::Unused; cp_count];
    let mut idx = 1usize;
    while idx < cp_count {
        let tag = reader.read_u8()?;
        match tag {
            1 => {
                let len = reader.read_u16()? as usize;
                let raw = reader.read_bytes(len)?;
                cp[idx] = CpEntry::Utf8(decode_mutf8(raw));
                idx += 1;
            }
            3 | 4 => {
                reader.skip(4)?;
                cp[idx] = CpEntry::Other;
                idx += 1;
            }
            5 | 6 => {
                // CONSTANT_Long and CONSTANT_Double occupy two constant pool slots per JVMS §4.4.5.
                reader.skip(8)?;
                cp[idx] = CpEntry::Other;
                idx += 2;
            }
            7 => {
                let name_idx = reader.read_u16()?;
                cp[idx] = CpEntry::Class(name_idx);
                idx += 1;
            }
            8 | 16 | 19 | 20 => {
                reader.skip(2)?;
                cp[idx] = CpEntry::Other;
                idx += 1;
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                reader.skip(4)?;
                cp[idx] = CpEntry::Other;
                idx += 1;
            }
            15 => {
                reader.skip(3)?;
                cp[idx] = CpEntry::Other;
                idx += 1;
            }
            other => bail!("unsupported constant pool tag {other} at index {idx}"),
        }
    }

    let access_flags = reader.read_u16()?;
    let this_idx = reader.read_u16()?;
    let super_idx = reader.read_u16()?;
    let this_class = resolve_class_name(&cp, this_idx)?;
    let super_class = if super_idx == 0 {
        None
    } else {
        Some(resolve_class_name(&cp, super_idx)?)
    };

    let iface_count = reader.read_u16()? as usize;
    let mut interfaces = Vec::with_capacity(iface_count);
    for _ in 0..iface_count {
        let iface_idx = reader.read_u16()?;
        interfaces.push(resolve_class_name(&cp, iface_idx)?);
    }

    let fields = parse_members(&mut reader, &cp)?;
    let methods = parse_members(&mut reader, &cp)?;

    Ok(ParsedClassFile {
        minor_version,
        major_version,
        access_flags,
        this_class,
        super_class,
        interfaces,
        fields,
        methods,
    })
}

/// One copy of a resource or `.class` file on the JVM classpath.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClasspathCopy {
    pub classpath_index: usize,
    pub classpath_entry: String,
    pub sha256: String,
    pub size: usize,
}

/// Class hierarchy, flag, and member ABI differences for one shadowed `.class` copy relative to
/// the classpath winner.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbiCopyDiff {
    pub classpath_entry: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_flags_diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub super_class_diff: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_interfaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_interfaces: Vec<String>,
}

/// Summary of ABI differences across duplicate `.class` copies on a classpath.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbiDiff {
    pub winner_entry: String,
    pub diffs: Vec<AbiCopyDiff>,
}

/// A `.class` or non-`META-INF/` resource present on two or more classpath entries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClasspathDuplicate {
    pub resource_path: String,
    pub is_class: bool,
    pub bytes_differ: bool,
    pub winner: ClasspathCopy,
    pub shadowed: Vec<ClasspathCopy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_diff: Option<AbiDiff>,
}

#[derive(Clone)]
struct ScannedCopy {
    resource_path: String,
    classpath_index: usize,
    classpath_entry: String,
    sha256: String,
    bytes: Vec<u8>,
}

fn is_archive_candidate(path: &Path, bytes: &[u8]) -> bool {
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "jar" | "zip" | "war"))
        .unwrap_or(false)
}

fn is_benign_metadata_resource(norm_path: &str) -> bool {
    if norm_path == "META-INF" || norm_path.starts_with("META-INF/") {
        return true;
    }
    if norm_path == "module-info.class" || norm_path.ends_with("/module-info.class") {
        return true;
    }
    let lower = norm_path.to_ascii_lowercase();
    if lower == "copyright.txt" || lower.ends_with("/copyright.txt") {
        return true;
    }
    if !norm_path.contains('/') && !lower.ends_with(".class") {
        let upper = norm_path.to_ascii_uppercase();
        if upper.starts_with("LICENSE") || upper.starts_with("NOTICE") || upper == "DEPENDENCIES" {
            return true;
        }
    }
    false
}

fn should_skip_resource(norm_path: &str, include_metadata: bool) -> bool {
    if norm_path.is_empty() || norm_path.ends_with('/') {
        return true;
    }
    !include_metadata && is_benign_metadata_resource(norm_path)
}

/// Why a classpath entry contributed nothing to the audit.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryProblemKind {
    /// The path does not exist.
    Missing,
    /// The path exists but could not be read or parsed (corrupt/truncated archive, permission
    /// error, a regular file that is not a JAR/ZIP).
    Unreadable,
}

/// A classpath entry that could not be scanned. Never silently dropped: it makes the audit
/// incomplete.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClasspathEntryProblem {
    pub classpath_index: usize,
    pub classpath_entry: String,
    pub problem: EntryProblemKind,
    pub reason: String,
}

const NOT_AN_ARCHIVE: &str = "not a directory or JAR/ZIP archive";

struct ClasspathScan {
    class_index: BTreeMap<ResourcePathKey, Vec<ScannedCopy>>,
    resource_index: BTreeMap<ResourcePathKey, Vec<ScannedCopy>>,
    readable_entries: usize,
    problems: Vec<ClasspathEntryProblem>,
    notes: Vec<String>,
}

struct EntryScanData {
    classes: Vec<(ResourcePathKey, String, String, Vec<u8>)>,
    resources: Vec<(ResourcePathKey, String, String, Vec<u8>)>,
    notes: Vec<String>,
}

fn is_manifest_path(raw_name: &str) -> bool {
    raw_name.eq_ignore_ascii_case("META-INF/MANIFEST.MF")
}

/// Splits raw JAR manifest bytes into physical lines on `\r\n`, `\n`, and standalone `\r`.
fn split_manifest_byte_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&bytes[start..i]);
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&bytes[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

/// Checks whether a JAR `META-INF/MANIFEST.MF` main section declares `Multi-Release: true`
/// per JEP 238 and OpenJDK `Attributes.read` + `Boolean.parseBoolean` semantics:
/// handles CRLF/LF/CR line endings and byte-level RFC continuation lines, requires the exact
/// `": "` header separator without trimming trailing/extra whitespace from the value, and uses
/// last-occurrence-wins semantics within the main attributes section.
pub(crate) fn manifest_declares_multi_release(bytes: &[u8]) -> bool {
    let mut logical_lines: Vec<Vec<u8>> = Vec::new();
    for raw_line in split_manifest_byte_lines(bytes) {
        if raw_line.is_empty() {
            if !logical_lines.is_empty() {
                break;
            }
            continue;
        }
        if let Some(cont) = raw_line.strip_prefix(b" ") {
            if let Some(last) = logical_lines.last_mut() {
                last.extend_from_slice(cont);
            }
        } else {
            logical_lines.push(raw_line.to_vec());
        }
    }
    let mut is_mr = false;
    for line in logical_lines {
        let Some(colon_pos) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let Some(val_bytes) = line[colon_pos + 1..].strip_prefix(b" ") else {
            continue;
        };
        let Ok(name) = std::str::from_utf8(&line[..colon_pos]) else {
            continue;
        };
        let Ok(value) = std::str::from_utf8(val_bytes) else {
            continue;
        };
        if name.eq_ignore_ascii_case("Multi-Release") {
            is_mr = value.eq_ignore_ascii_case("true");
        }
    }
    is_mr
}

/// Parse a canonical JEP 238 `META-INF/versions/<N>/<logical_path>` entry into
/// `(version, logical_path)`. Rejects non-canonical version directories, leading slashes,
/// and attempts to version `META-INF` itself.
fn parse_mr_versioned_path(norm_path: &str) -> Option<(u16, &str)> {
    let after = norm_path.strip_prefix("META-INF/versions/")?;
    let (ver_str, rest) = after.split_once('/')?;
    if ver_str.is_empty()
        || ver_str.starts_with('0')
        || !ver_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ver = ver_str.parse::<u16>().ok()?;
    if ver < 9
        || rest.is_empty()
        || rest.starts_with('/')
        || rest == "META-INF"
        || rest.starts_with("META-INF/")
    {
        return None;
    }
    Some((ver, rest))
}

/// Classify a JAR `.class` entry into `(release_version, canonical_class_path)`.
/// Base entries return `version = 0`; JEP 238 `META-INF/versions/<N>/<class_path>` entries
/// return `version = N` (`N >= 9`). Returns `None` for leading-slash entries, `module-info.class`,
/// and non-class entries.
fn classify_jar_class_entry(raw_name: &str) -> Option<(u16, String)> {
    if raw_name.is_empty()
        || raw_name.starts_with('/')
        || raw_name.ends_with('/')
        || raw_name.contains('\\')
        || !raw_name.ends_with(".class")
    {
        return None;
    }
    let (version, rel_path) = if raw_name.starts_with("META-INF/versions/") {
        parse_mr_versioned_path(raw_name)?
    } else if raw_name.starts_with("META-INF/") {
        return None;
    } else {
        (0u16, raw_name)
    };

    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if file_name == "module-info.class" {
        return None;
    }
    Some((version, rel_path.to_string()))
}

/// Scan one classpath entry; `Err` carries the problem without aborting the whole audit.
fn scan_entry(
    entry: &Path,
    include_metadata: bool,
    target_java_release: Option<u16>,
) -> std::result::Result<EntryScanData, (EntryProblemKind, String)> {
    let target_release = target_java_release.unwrap_or(DEFAULT_TARGET_JAVA_RELEASE);
    let unreadable = |e: &dyn std::fmt::Display| (EntryProblemKind::Unreadable, e.to_string());
    let meta = match fs::metadata(entry) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err((EntryProblemKind::Missing, "does not exist".to_string()))
        }
        Err(e) => return Err(unreadable(&e)),
    };
    let mut classes = Vec::new();
    let mut resources = Vec::new();
    let mut notes = Vec::new();
    if meta.is_dir() {
        let (files, dir_notes) = collect_directory_files_with_symlinks(entry)
            .map_err(|e| unreadable(&format!("failed walking directory: {e:#}")))?;
        notes.extend(dir_notes);
        for walked in files {
            let norm = walked.rel_display;
            let full_path = walked.full_path;
            if norm.is_empty() || norm.ends_with('/') {
                continue;
            }
            let is_runtime_class =
                norm.ends_with(".class") && !is_benign_metadata_resource(&norm);
            if !is_runtime_class && should_skip_resource(&norm, include_metadata) {
                continue;
            }
            let bytes = fs::read(&full_path).map_err(|e| {
                unreadable(&format!("failed to read '{}': {e}", full_path.display()))
            })?;
            let sha256 = sha256_prefixed(&bytes);
            if is_runtime_class {
                classes.push((walked.key, norm, sha256, bytes));
            } else {
                resources.push((walked.key, norm, sha256, bytes));
            }
        }
    } else {
        let raw = fs::read(entry).map_err(|e| unreadable(&e))?;
        if !is_archive_candidate(entry, &raw) {
            return Err(unreadable(&NOT_AN_ARCHIVE));
        }
        let zip_entries = read_zip_entries_with_data(&raw)
            .map_err(|e| unreadable(&format!("corrupt or truncated archive: {e:#}")))?;

        let is_multi_release = zip_entries
            .iter()
            .rfind(|(info, _)| is_manifest_path(&info.name))
            .is_some_and(|(_, mf_bytes)| manifest_declares_multi_release(mf_bytes));

        let mut selected_classes: BTreeMap<String, (u16, String, Vec<u8>)> = BTreeMap::new();
        let mut selected_resources: BTreeMap<String, (u16, String, Vec<u8>)> = BTreeMap::new();

        for (info, data) in zip_entries {
            let entry_name = info.name;
            if entry_name.is_empty() || entry_name.ends_with('/') {
                continue;
            }
            let sha256 = info
                .content_sha256
                .unwrap_or_else(|| sha256_prefixed(&data));

            if let Some((version, class_path)) = classify_jar_class_entry(&entry_name) {
                if (!is_multi_release && version > 0) || version > target_release {
                    continue;
                }
                match selected_classes.get(&class_path) {
                    Some((existing_ver, _, _)) if version < *existing_ver => {}
                    _ => {
                        selected_classes.insert(class_path, (version, sha256, data));
                    }
                }
                continue;
            }

            if entry_name.starts_with('/') && entry_name.ends_with(".class") {
                continue;
            }

            let (res_ver, res_path) =
                if is_multi_release && entry_name.starts_with("META-INF/versions/") {
                    if let Some((ver, rel)) = parse_mr_versioned_path(&entry_name) {
                        if ver > target_release {
                            continue;
                        }
                        (ver, rel.to_string())
                    } else {
                        (0u16, entry_name)
                    }
                } else {
                    (0u16, entry_name)
                };

            if should_skip_resource(&res_path, include_metadata) {
                continue;
            }
            match selected_resources.get(&res_path) {
                Some((existing_ver, _, _)) if res_ver < *existing_ver => {}
                _ => {
                    selected_resources.insert(res_path, (res_ver, sha256, data));
                }
            }
        }

        classes.extend(
            selected_classes
                .into_iter()
                .map(|(path, (_, sha256, bytes))| (ResourcePathKey::Utf8(path.clone()), path, sha256, bytes)),
        );
        resources.extend(
            selected_resources
                .into_iter()
                .map(|(path, (_, sha256, bytes))| (ResourcePathKey::Utf8(path.clone()), path, sha256, bytes)),
        );
    }
    Ok(EntryScanData {
        classes,
        resources,
        notes,
    })
}

fn scan_classpath_with_release(
    entries: &[PathBuf],
    include_metadata: bool,
    target_java_release: Option<u16>,
) -> ClasspathScan {
    let mut class_index: BTreeMap<ResourcePathKey, Vec<ScannedCopy>> = BTreeMap::new();
    let mut resource_index: BTreeMap<ResourcePathKey, Vec<ScannedCopy>> = BTreeMap::new();
    let mut readable_entries = 0usize;
    let mut problems = Vec::new();
    let mut notes = Vec::new();

    for (cp_idx, entry) in entries.iter().enumerate() {
        let cp_label = entry.to_string_lossy().into_owned();
        match scan_entry(entry, include_metadata, target_java_release) {
            Ok(data) => {
                readable_entries += 1;
                notes.extend(data.notes);
                for (key, display_path, sha256, bytes) in data.classes {
                    class_index.entry(key).or_default().push(ScannedCopy {
                        resource_path: display_path,
                        classpath_index: cp_idx,
                        classpath_entry: cp_label.clone(),
                        sha256,
                        bytes,
                    });
                }
                for (key, display_path, sha256, bytes) in data.resources {
                    resource_index.entry(key).or_default().push(ScannedCopy {
                        resource_path: display_path,
                        classpath_index: cp_idx,
                        classpath_entry: cp_label.clone(),
                        sha256,
                        bytes,
                    });
                }
            }
            Err((problem, reason)) => problems.push(ClasspathEntryProblem {
                classpath_index: cp_idx,
                classpath_entry: cp_label,
                problem,
                reason,
            }),
        }
    }

    ClasspathScan {
        class_index,
        resource_index,
        readable_entries,
        problems,
        notes,
    }
}

fn linkage_relevant_method_flags(access_flags: u16, name: &str) -> u16 {
    const ACC_PUBLIC: u16 = 0x0001;
    const ACC_PRIVATE: u16 = 0x0002;
    const ACC_PROTECTED: u16 = 0x0004;
    const ACC_STATIC: u16 = 0x0008;
    const ACC_FINAL: u16 = 0x0010;
    const ACC_ABSTRACT: u16 = 0x0400;

    let mut mask = ACC_PUBLIC | ACC_PRIVATE | ACC_PROTECTED | ACC_STATIC | ACC_ABSTRACT;
    if (access_flags & (ACC_PRIVATE | ACC_STATIC)) == 0
        && name != "<init>"
        && name != "<clinit>"
    {
        mask |= ACC_FINAL;
    }
    access_flags & mask
}

fn linkage_relevant_field_flags(access_flags: u16) -> u16 {
    const ACC_PUBLIC: u16 = 0x0001;
    const ACC_PRIVATE: u16 = 0x0002;
    const ACC_PROTECTED: u16 = 0x0004;
    const ACC_STATIC: u16 = 0x0008;
    const ACC_FINAL: u16 = 0x0010;

    let mut mask = ACC_PUBLIC | ACC_PRIVATE | ACC_PROTECTED | ACC_STATIC;
    if (access_flags & ACC_PRIVATE) == 0 {
        mask |= ACC_FINAL;
    }
    access_flags & mask
}

fn format_linkage_flags(flags: u16) -> String {
    const ACC_PUBLIC: u16 = 0x0001;
    const ACC_PRIVATE: u16 = 0x0002;
    const ACC_PROTECTED: u16 = 0x0004;
    const ACC_STATIC: u16 = 0x0008;
    const ACC_FINAL: u16 = 0x0010;
    const ACC_ABSTRACT: u16 = 0x0400;

    let mut parts = Vec::new();
    if (flags & ACC_PUBLIC) != 0 {
        parts.push("public");
    } else if (flags & ACC_PROTECTED) != 0 {
        parts.push("protected");
    } else if (flags & ACC_PRIVATE) != 0 {
        parts.push("private");
    } else {
        parts.push("package-private");
    }
    if (flags & ACC_STATIC) != 0 {
        parts.push("static");
    } else {
        parts.push("instance");
    }
    if (flags & ACC_FINAL) != 0 {
        parts.push("final");
    }
    if (flags & ACC_ABSTRACT) != 0 {
        parts.push("abstract");
    }
    parts.join(" ")
}

fn linkage_relevant_class_flags(access_flags: u16) -> u16 {
    const ACC_PUBLIC: u16 = 0x0001;
    const ACC_FINAL: u16 = 0x0010;
    const ACC_INTERFACE: u16 = 0x0200;
    const ACC_ABSTRACT: u16 = 0x0400;

    access_flags & (ACC_PUBLIC | ACC_FINAL | ACC_INTERFACE | ACC_ABSTRACT)
}

fn format_class_linkage_flags(flags: u16) -> String {
    const ACC_PUBLIC: u16 = 0x0001;
    const ACC_FINAL: u16 = 0x0010;
    const ACC_INTERFACE: u16 = 0x0200;
    const ACC_ABSTRACT: u16 = 0x0400;

    let mut parts = Vec::new();
    if (flags & ACC_PUBLIC) != 0 {
        parts.push("public");
    } else {
        parts.push("package-private");
    }
    if (flags & ACC_FINAL) != 0 {
        parts.push("final");
    }
    if (flags & ACC_ABSTRACT) != 0 {
        parts.push("abstract");
    }
    if (flags & ACC_INTERFACE) != 0 {
        parts.push("interface");
    } else {
        parts.push("class");
    }
    parts.join(" ")
}

type MemberFlagMap = BTreeMap<(String, String), u16>;

fn member_maps(parsed: &ParsedClassFile) -> (MemberFlagMap, MemberFlagMap) {
    let methods = parsed
        .methods
        .iter()
        .map(|m| {
            (
                (m.name.clone(), m.descriptor.clone()),
                linkage_relevant_method_flags(m.access_flags, &m.name),
            )
        })
        .collect();
    let fields = parsed
        .fields
        .iter()
        .map(|f| {
            (
                (f.name.clone(), f.descriptor.clone()),
                linkage_relevant_field_flags(f.access_flags),
            )
        })
        .collect();
    (methods, fields)
}

fn diff_member_maps(
    winner: &MemberFlagMap,
    other: &MemberFlagMap,
    is_method: bool,
) -> (Vec<String>, Vec<String>) {
    let fmt_base = |name: &str, desc: &str| {
        if is_method {
            format!("{name}{desc}")
        } else {
            format!("{name}:{desc}")
        }
    };
    let mut missing = Vec::new();
    let mut extra = Vec::new();

    for (key @ (name, desc), &other_flags) in other {
        let base = fmt_base(name, desc);
        match winner.get(key) {
            None => missing.push(base),
            Some(&win_flags) if win_flags != other_flags => {
                missing.push(format!("{base} [{}]", format_linkage_flags(other_flags)));
                extra.push(format!("{base} [{}]", format_linkage_flags(win_flags)));
            }
            Some(_) => {}
        }
    }
    for (key @ (name, desc), _) in winner {
        if !other.contains_key(key) {
            extra.push(fmt_base(name, desc));
        }
    }

    (missing, extra)
}

fn compute_abi_diff(copies: &[ScannedCopy]) -> Option<AbiDiff> {
    let winner = copies.first()?;
    let winner_parsed = parse_class_file(&winner.bytes).ok()?;
    let win_class_flags = linkage_relevant_class_flags(winner_parsed.access_flags);
    let win_ifaces: BTreeSet<&str> = winner_parsed
        .interfaces
        .iter()
        .map(String::as_str)
        .collect();
    let (win_methods, win_fields) = member_maps(&winner_parsed);

    let mut diffs = Vec::new();
    for copy in copies.iter().skip(1) {
        let Ok(other_parsed) = parse_class_file(&copy.bytes) else {
            continue;
        };
        let other_class_flags = linkage_relevant_class_flags(other_parsed.access_flags);
        let class_flags_diff = (win_class_flags != other_class_flags).then(|| {
            format!(
                "winner [{}] vs shadowed [{}]",
                format_class_linkage_flags(win_class_flags),
                format_class_linkage_flags(other_class_flags)
            )
        });
        let super_class_diff = (winner_parsed.super_class != other_parsed.super_class).then(|| {
            format!(
                "winner [{}] vs shadowed [{}]",
                winner_parsed.super_class.as_deref().unwrap_or("<none>"),
                other_parsed.super_class.as_deref().unwrap_or("<none>")
            )
        });
        let other_ifaces: BTreeSet<&str> = other_parsed
            .interfaces
            .iter()
            .map(String::as_str)
            .collect();
        let missing_interfaces: Vec<String> = other_ifaces
            .difference(&win_ifaces)
            .map(|s| (*s).to_string())
            .collect();
        let extra_interfaces: Vec<String> = win_ifaces
            .difference(&other_ifaces)
            .map(|s| (*s).to_string())
            .collect();
        let (other_methods, other_fields) = member_maps(&other_parsed);
        let (missing_methods, extra_methods) = diff_member_maps(&win_methods, &other_methods, true);
        let (missing_fields, extra_fields) = diff_member_maps(&win_fields, &other_fields, false);

        if !missing_methods.is_empty()
            || !extra_methods.is_empty()
            || !missing_fields.is_empty()
            || !extra_fields.is_empty()
            || class_flags_diff.is_some()
            || super_class_diff.is_some()
            || !missing_interfaces.is_empty()
            || !extra_interfaces.is_empty()
        {
            diffs.push(AbiCopyDiff {
                classpath_entry: copy.classpath_entry.clone(),
                missing_methods,
                extra_methods,
                missing_fields,
                extra_fields,
                class_flags_diff,
                super_class_diff,
                missing_interfaces,
                extra_interfaces,
            });
        }
    }

    if diffs.is_empty() {
        None
    } else {
        Some(AbiDiff {
            winner_entry: winner.classpath_entry.clone(),
            diffs,
        })
    }
}

fn to_classpath_copy(c: &ScannedCopy) -> ClasspathCopy {
    ClasspathCopy {
        classpath_index: c.classpath_index,
        classpath_entry: c.classpath_entry.clone(),
        sha256: c.sha256.clone(),
        size: c.bytes.len(),
    }
}

fn duplicates_from_index(
    index: &BTreeMap<ResourcePathKey, Vec<ScannedCopy>>,
) -> Vec<ClasspathDuplicate> {
    let mut duplicates = Vec::new();
    for (key, copies) in index {
        if copies.len() < 2 {
            continue;
        }
        let resource_path = copies
            .first()
            .map(|c| c.resource_path.clone())
            .unwrap_or_else(|| key.to_display_string());
        let is_class = resource_path.ends_with(".class");
        let first_sha = &copies[0].sha256;
        let bytes_differ = copies.iter().skip(1).any(|c| &c.sha256 != first_sha);
        let abi_diff = if is_class && bytes_differ {
            compute_abi_diff(copies)
        } else {
            None
        };
        duplicates.push(ClasspathDuplicate {
            resource_path,
            is_class,
            bytes_differ,
            winner: to_classpath_copy(&copies[0]),
            shadowed: copies.iter().skip(1).map(to_classpath_copy).collect(),
            abi_diff,
        });
    }
    duplicates
}

fn duplicates_from_scan(scan: &ClasspathScan) -> Vec<ClasspathDuplicate> {
    let mut duplicates = duplicates_from_index(&scan.class_index);
    duplicates.extend(duplicates_from_index(&scan.resource_index));
    duplicates.sort_by(|a, b| a.resource_path.cmp(&b.resource_path));
    duplicates
}

/// Scan classpath JARs/ZIPs and directories and report duplicate `.class` files and resources.
///
/// When `include_metadata` is `false`, benign metadata (`META-INF/*`, `module-info.class`,
/// `COPYRIGHT.txt`, and root-level `LICENSE*` / `NOTICE*` / `DEPENDENCIES`) is skipped.
pub fn detect_classpath_duplicates_with_options(
    entries: &[PathBuf],
    include_metadata: bool,
) -> Result<Vec<ClasspathDuplicate>> {
    detect_classpath_duplicates_with_release(entries, include_metadata, None)
}

/// Like [`detect_classpath_duplicates_with_options`], selecting multi-release JAR class entries
/// up to `target_java_release` (defaults to Java 25 when `None`).
pub fn detect_classpath_duplicates_with_release(
    entries: &[PathBuf],
    include_metadata: bool,
    target_java_release: Option<u16>,
) -> Result<Vec<ClasspathDuplicate>> {
    let scan = scan_classpath_with_release(entries, include_metadata, target_java_release);
    // Missing entries are tolerated here (JVM semantics); an unreadable archive is an error.
    if let Some(p) = scan
        .problems
        .iter()
        .find(|p| p.problem == EntryProblemKind::Unreadable && p.reason != NOT_AN_ARCHIVE)
    {
        bail!("classpath entry '{}' is unreadable: {}", p.classpath_entry, p.reason);
    }
    Ok(duplicates_from_scan(&scan))
}

/// Scan classpath JARs/ZIPs and directories and report duplicate `.class` files and non-metadata resources.
pub fn detect_classpath_duplicates(entries: &[PathBuf]) -> Result<Vec<ClasspathDuplicate>> {
    detect_classpath_duplicates_with_options(entries, false)
}

/// Kind of JVM linkage error or member lookup query.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkageErrorKind {
    NoSuchMethodError,
    NoSuchFieldError,
    ClassNotFoundException,
    NoClassDefFoundError,
    MemberLookup,
}

/// Structured query parsed from a JVM linkage exception or `ClassName#member` string.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkageQuery {
    pub raw: String,
    pub kind: LinkageErrorKind,
    pub class_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_descriptor: Option<String>,
}

fn normalize_binary_class_name(raw: &str) -> String {
    let mut s = raw.trim().trim_end_matches(".class");
    if s.starts_with('L') && s.ends_with(';') && s.len() > 2 && s.contains('/') {
        s = &s[1..s.len() - 1];
    }
    s.replace('/', ".")
}

fn parse_jvm_field_type(bytes: &[u8], pos: &mut usize) -> bool {
    while *pos < bytes.len() && bytes[*pos] == b'[' {
        *pos += 1;
    }
    let Some(&ch) = bytes.get(*pos) else {
        return false;
    };
    match ch {
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' => {
            *pos += 1;
            true
        }
        b'L' => {
            *pos += 1;
            let start = *pos;
            while *pos < bytes.len() && bytes[*pos] != b';' {
                let c = bytes[*pos];
                if matches!(c, b'.' | b'[' | b'(' | b')') || c.is_ascii_whitespace() {
                    return false;
                }
                *pos += 1;
            }
            if *pos <= start || *pos >= bytes.len() || bytes[*pos] != b';' {
                return false;
            }
            let inner = &bytes[start..*pos];
            if inner.first() == Some(&b'/')
                || inner.last() == Some(&b'/')
                || inner.windows(2).any(|w| w == b"//")
            {
                return false;
            }
            *pos += 1;
            true
        }
        _ => false,
    }
}

/// Validates JVMS §4.3.3 method descriptors (e.g. `(I)I`, `(II)V`, `([I)J`,
/// `(Ljava/lang/String;)V`) as well as parameter-list prefix descriptors ending in `)`
/// (e.g. `()`, `(I)`, `([Ljava/lang/String;)`).
fn is_valid_jvm_method_descriptor_or_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'(') {
        return false;
    }
    let mut pos = 1usize;
    while pos < bytes.len() && bytes[pos] != b')' {
        if !parse_jvm_field_type(bytes, &mut pos) {
            return false;
        }
    }
    if pos >= bytes.len() || bytes[pos] != b')' {
        return false;
    }
    pos += 1;
    if pos == bytes.len() {
        return true;
    }
    if bytes[pos] == b'V' {
        pos += 1;
        return pos == bytes.len();
    }
    parse_jvm_field_type(bytes, &mut pos) && pos == bytes.len()
}

fn is_valid_jvm_field_descriptor(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    parse_jvm_field_type(bytes, &mut pos) && pos == bytes.len()
}

fn field_type_to_descriptor(ty: &str) -> String {
    let trimmed = ty.trim();
    if (trimmed.starts_with('[') || (trimmed.starts_with('L') && trimmed.ends_with(';')))
        && is_valid_jvm_field_descriptor(trimmed)
    {
        return trimmed.to_string();
    }
    java_type_to_descriptor(trimmed)
}

fn strip_java_field_modifiers(mut ty: &str) -> &str {
    loop {
        let trimmed = ty.trim_start();
        let Some((first, rest)) = trimmed.split_once(char::is_whitespace) else {
            return if matches!(
                trimmed,
                "public" | "protected" | "private" | "static" | "final" | "volatile" | "transient"
            ) {
                ""
            } else {
                trimmed
            };
        };
        if matches!(
            first,
            "public" | "protected" | "private" | "static" | "final" | "volatile" | "transient"
        ) {
            ty = rest;
        } else {
            return trimmed;
        }
    }
}

fn is_valid_java_identifier_segment(seg: &str) -> bool {
    let mut chars = seg.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn is_valid_java_field_type(ty: &str) -> bool {
    let trimmed = ty.trim();
    if trimmed.is_empty() {
        return false;
    }
    if (trimmed.starts_with('[') || (trimmed.starts_with('L') && trimmed.ends_with(';')))
        && is_valid_jvm_field_descriptor(trimmed)
    {
        return true;
    }
    let mut base = trimmed;
    while let Some(stripped) = base.strip_suffix("[]") {
        base = stripped.trim_end();
    }
    if base.is_empty() || base.chars().any(char::is_whitespace) {
        return false;
    }
    if matches!(
        base,
        "boolean" | "byte" | "short" | "char" | "int" | "long" | "float" | "double"
    ) {
        return true;
    }
    if matches!(
        base,
        "public"
            | "protected"
            | "private"
            | "static"
            | "final"
            | "volatile"
            | "transient"
            | "void"
    ) {
        return false;
    }
    if base.contains('.') && base.contains('/') {
        return false;
    }
    let sep = if base.contains('/') { '/' } else { '.' };
    base.split(sep).all(is_valid_java_identifier_segment)
}

fn split_qualified_field_token(token: &str) -> Option<(String, String, Option<String>)> {
    let (member_token, desc) = if let Some((lhs, rhs)) = token.rsplit_once(':') {
        if !lhs.is_empty() && is_valid_jvm_field_descriptor(rhs) {
            (lhs, Some(rhs.to_string()))
        } else {
            (token, None)
        }
    } else {
        (token, None)
    };
    let (cls, field) = member_token.rsplit_once('.')?;
    let cls_norm = normalize_binary_class_name(cls);
    let field_clean = field.trim_end_matches([',', ')']);
    if cls_norm.is_empty() || field_clean.is_empty() {
        return None;
    }
    Some((cls_norm, field_clean.to_string(), desc))
}

fn split_strict_qualified_field_token(token: &str) -> Option<(String, String, Option<String>)> {
    if token.starts_with('(') {
        return None;
    }
    let (cls_norm, field_clean, desc) = split_qualified_field_token(token)?;
    if !is_valid_java_identifier_segment(&field_clean) {
        return None;
    }
    if !cls_norm.split('.').all(is_valid_java_identifier_segment) {
        return None;
    }
    Some((cls_norm, field_clean, desc))
}

fn java_type_to_descriptor(ty: &str) -> String {
    let mut t = ty.trim();
    let mut array_dims = 0usize;
    while let Some(stripped) = t.strip_suffix("[]") {
        array_dims += 1;
        t = stripped.trim();
    }
    let base = match t {
        "void" => "V".to_string(),
        "boolean" => "Z".to_string(),
        "byte" => "B".to_string(),
        "short" => "S".to_string(),
        "char" => "C".to_string(),
        "int" => "I".to_string(),
        "long" => "J".to_string(),
        "float" => "F".to_string(),
        "double" => "D".to_string(),
        other => format!("L{};", other.replace('.', "/")),
    };
    format!("{}{}", "[".repeat(array_dims), base)
}

fn parse_method_target(target: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = target.trim().trim_matches('\'').trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(paren_idx) = trimmed.find('(') {
        let before_paren = trimmed[..paren_idx].trim();
        let after_paren = &trimmed[paren_idx..];

        // Java 14+ friendly format: "<retType> <pkg.Class.method>(<arg1>, <arg2>)"
        if let Some((ret_part, cls_and_method)) = before_paren.rsplit_once(char::is_whitespace) {
            let ret_type = ret_part.split_whitespace().last().unwrap_or(ret_part);
            let (cls, method) = cls_and_method.rsplit_once('.')?;
            let args_inner = after_paren
                .strip_prefix('(')
                .and_then(|s| s.split(')').next())
                .unwrap_or("")
                .trim();
            let args_desc: String = if args_inner.is_empty() {
                String::new()
            } else {
                args_inner
                    .split(',')
                    .map(|a| java_type_to_descriptor(a.trim()))
                    .collect()
            };
            let desc = format!("({args_desc}){}", java_type_to_descriptor(ret_type));
            return Some((
                normalize_binary_class_name(cls),
                method.to_string(),
                Some(desc),
            ));
        }

        // Classic JVM format: "com.example.Foo.bar(Ljava/lang/String;)V"
        let (cls, method) = before_paren.rsplit_once('.')?;
        let desc = after_paren
            .split_whitespace()
            .next()
            .map(str::to_string);
        return Some((normalize_binary_class_name(cls), method.to_string(), desc));
    }

    let (cls, method) = trimmed.rsplit_once('.')?;
    Some((
        normalize_binary_class_name(cls),
        method.to_string(),
        None,
    ))
}

fn parse_field_target(target: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = target.trim();
    if let Some(rest) = trimmed.strip_prefix("Class ") {
        if let Some((cls_part, field_part)) = rest.split_once(" does not have member field ") {
            let cls = cls_part.trim().trim_matches('\'');
            let field_raw = {
                let fp = field_part.trim();
                if let Some(after_quote) = fp.strip_prefix('\'') {
                    after_quote
                        .split_once('\'')
                        .map(|(inside, _)| inside.trim())
                        .unwrap_or_else(|| fp.trim_matches('\'').trim())
                } else {
                    fp.trim_matches('\'').trim()
                }
            };
            if cls.is_empty() || field_raw.is_empty() {
                return None;
            }
            let (field_name, field_desc) =
                if let Some((ty_part, name_part)) = field_raw.rsplit_once(char::is_whitespace) {
                    let ty_clean = strip_java_field_modifiers(ty_part.trim());
                    let name = name_part.trim().trim_end_matches(['.', ',', ';', ')']);
                    if name.is_empty() {
                        return None;
                    }
                    let desc = (!ty_clean.is_empty()).then(|| field_type_to_descriptor(ty_clean));
                    (name.to_string(), desc)
                } else {
                    let name = field_raw.trim_end_matches(['.', ',', ';', ')']);
                    if name.is_empty() {
                        return None;
                    }
                    (name.to_string(), None)
                };
            return Some((normalize_binary_class_name(cls), field_name, field_desc));
        }
    }

    if let Some(unquoted) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .map(str::trim)
    {
        if let Some((ty_part, rest_token)) = unquoted.rsplit_once(char::is_whitespace) {
            let ty_clean = strip_java_field_modifiers(ty_part.trim());
            if ty_clean.is_empty() || is_valid_java_field_type(ty_clean) {
                if let Some((cls, field, explicit_desc)) =
                    split_strict_qualified_field_token(rest_token.trim())
                {
                    let desc = explicit_desc.or_else(|| {
                        (!ty_clean.is_empty()).then(|| field_type_to_descriptor(ty_clean))
                    });
                    return Some((cls, field, desc));
                }
            }
        }
        return split_qualified_field_token(unquoted);
    }

    if let Some((ty_part, rest_token)) = trimmed.rsplit_once(char::is_whitespace) {
        let rest_clean = rest_token.trim().trim_matches('\'');
        let ty_clean = strip_java_field_modifiers(ty_part.trim());
        if is_valid_java_field_type(ty_clean) {
            if let Some((cls, field, explicit_desc)) =
                split_strict_qualified_field_token(rest_clean)
            {
                let desc = explicit_desc.or_else(|| Some(field_type_to_descriptor(ty_clean)));
                return Some((cls, field, desc));
            }
        }
    }

    let token = trimmed.split_whitespace().next()?.trim_matches('\'');
    split_qualified_field_token(token)
}

fn after_marker<'a>(raw: &'a str, marker: &str) -> Option<&'a str> {
    let pos = raw.find(marker)?;
    Some(raw[pos + marker.len()..].trim())
}

/// Parse a JVM linkage error message or `ClassName#member` query string.
pub fn parse_linkage_error(raw: &str) -> Option<LinkageQuery> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = after_marker(trimmed, "NoSuchMethodError:") {
        let (class_name, member_name, member_descriptor) = parse_method_target(rest)?;
        return Some(LinkageQuery {
            raw: trimmed.to_string(),
            kind: LinkageErrorKind::NoSuchMethodError,
            class_name,
            member_name: Some(member_name),
            member_descriptor,
        });
    }

    if let Some(rest) = after_marker(trimmed, "NoSuchFieldError:") {
        let (class_name, member_name, member_descriptor) = parse_field_target(rest)?;
        return Some(LinkageQuery {
            raw: trimmed.to_string(),
            kind: LinkageErrorKind::NoSuchFieldError,
            class_name,
            member_name: Some(member_name),
            member_descriptor,
        });
    }

    if let Some(rest) = after_marker(trimmed, "ClassNotFoundException:") {
        let token = rest
            .split_whitespace()
            .next()?
            .trim_end_matches([',', ':', ')']);
        if token.is_empty() {
            return None;
        }
        return Some(LinkageQuery {
            raw: trimmed.to_string(),
            kind: LinkageErrorKind::ClassNotFoundException,
            class_name: normalize_binary_class_name(token),
            member_name: None,
            member_descriptor: None,
        });
    }

    if let Some(rest) = after_marker(trimmed, "NoClassDefFoundError:") {
        let cleaned = rest
            .strip_prefix("Could not initialize class ")
            .unwrap_or(rest)
            .trim();
        let token = cleaned
            .split_whitespace()
            .next()?
            .trim_end_matches([',', ':', ')']);
        if token.is_empty() {
            return None;
        }
        return Some(LinkageQuery {
            raw: trimmed.to_string(),
            kind: LinkageErrorKind::NoClassDefFoundError,
            class_name: normalize_binary_class_name(token),
            member_name: None,
            member_descriptor: None,
        });
    }

    if let Some((cls_part, member_part)) = trimmed.split_once('#') {
        let cls_clean = cls_part.trim();
        let member_clean = member_part.trim();
        if cls_clean.is_empty() || member_clean.is_empty() {
            return None;
        }
        let (member_name, member_descriptor) = if let Some(paren_idx) = member_clean.find('(') {
            let name = member_clean[..paren_idx].trim().to_string();
            let desc_raw = member_clean[paren_idx..].trim();
            let desc = if is_valid_jvm_method_descriptor_or_prefix(desc_raw) {
                desc_raw.to_string()
            } else if let Some(close_idx) = desc_raw.find(')') {
                let args = &desc_raw[1..close_idx];
                let ret = desc_raw[close_idx + 1..].trim();
                let args_desc: String = if args.trim().is_empty() {
                    String::new()
                } else {
                    args.split(',')
                        .map(|a| java_type_to_descriptor(a.trim()))
                        .collect()
                };
                if ret.is_empty() {
                    format!("({args_desc})")
                } else {
                    format!("({args_desc}){}", java_type_to_descriptor(ret))
                }
            } else {
                desc_raw.to_string()
            };
            (name, Some(desc))
        } else if let Some((name_part, desc_part)) = member_clean.split_once(':') {
            let name_clean = name_part.trim();
            let desc_clean = desc_part.trim();
            if !name_clean.is_empty() && is_valid_jvm_field_descriptor(desc_clean) {
                (name_clean.to_string(), Some(desc_clean.to_string()))
            } else {
                (member_clean.to_string(), None)
            }
        } else {
            (member_clean.to_string(), None)
        };

        return Some(LinkageQuery {
            raw: trimmed.to_string(),
            kind: LinkageErrorKind::MemberLookup,
            class_name: normalize_binary_class_name(cls_clean),
            member_name: Some(member_name),
            member_descriptor,
        });
    }

    None
}

/// Details about one classpath entry containing a queried class.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassOccurrence {
    pub classpath_index: usize,
    pub classpath_entry: String,
    pub is_winner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_member: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matching_members: Vec<String>,
}

/// Resolution result for a single linkage error or `ClassName#member` query.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkageResolution {
    pub query: LinkageQuery,
    pub class_found: bool,
    pub occurrences: Vec<ClassOccurrence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_has_member: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries_with_member: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries_without_member: Vec<String>,
    pub diagnosis: String,
}

/// Complete classpath duplicate and linkage resolution audit report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClasspathAuditReport {
    /// Number of classpath entries given (readable or not).
    pub entries_scanned: usize,
    pub resources_indexed: usize,
    /// Every per-resource duplicate record (identical, byte-different, and ABI-different).
    pub duplicates: Vec<ClasspathDuplicate>,
    pub resolutions: Vec<LinkageResolution>,
    /// The classpath entries in order, as audited.
    #[serde(default)]
    pub classpath_entries: Vec<String>,
    /// Entries that were scanned successfully.
    #[serde(default)]
    pub readable_entries: usize,
    /// Entries that do not exist.
    #[serde(default)]
    pub missing_entries: usize,
    /// Entries that exist but could not be read or parsed.
    #[serde(default)]
    pub unreadable_entries: usize,
    /// True when any entry is missing or unreadable, or directory scanning encountered an
    /// unreadable/cyclic symlink: the audit did not see the whole classpath.
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_problems: Vec<ClasspathEntryProblem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scan_notes: Vec<String>,
    /// Duplicates aggregated per (winner entry, shadowed entry) pair, most severe first.
    #[serde(default)]
    pub duplicate_pairs: Vec<DuplicatePairSummary>,
    /// Duplicate `.class` files whose shadowed copy has a different member ABI than the winner.
    #[serde(default)]
    pub conflicting_duplicates: usize,
    /// Duplicates whose bytes are identical to the winner's (not linkage conflicts).
    #[serde(default)]
    pub identical_duplicates: usize,
    /// How the classpath was obtained (set by the CLI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classpath_source: Option<ClasspathSource>,
    /// Overall verdict (set by the CLI; depends on `--allow-missing`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ClasspathAuditVerdict>,
    /// Concrete remediation hints derived from the conflicts found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fix_hints: Vec<String>,
}

/// Maximum number of sample resource names kept per duplicate pair; the counts are always exact.
pub const DUPLICATE_PAIR_SAMPLE_LIMIT: usize = 5;

/// Duplicates aggregated for one (winner entry, shadowed entry) pair.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicatePairSummary {
    pub winner_index: usize,
    pub winner_entry: String,
    pub shadowed_index: usize,
    pub shadowed_entry: String,
    /// Resources (classes and other files) present in both entries.
    pub duplicates: usize,
    /// Of those, `.class` files.
    pub classes: usize,
    /// Duplicates with identical bytes (not linkage conflicts).
    pub identical_duplicates: usize,
    /// `.class` duplicates whose bytes differ.
    pub classes_differ: usize,
    /// `.class` duplicates with missing/extra members versus the winner (linkage conflicts).
    pub abi_differ: usize,
    /// Non-class resources whose bytes differ.
    pub resources_differ: usize,
    /// First `DUPLICATE_PAIR_SAMPLE_LIMIT` ABI-different class paths (of `abi_differ`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub abi_conflict_samples: Vec<String>,
    /// First `DUPLICATE_PAIR_SAMPLE_LIMIT` byte-different resources without an ABI difference.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differing_samples: Vec<String>,
}

/// Where the audited classpath came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClasspathSourceKind {
    /// `--cp` given by the user.
    Explicit,
    /// The resolved `Test` task runtime classpath cached by an earlier Gradle probe
    /// (`.rewind-rt/cache/classpath/*.json`, written by `rewind check`).
    CachedGradleProbe,
    /// Heuristic discovery from build output directories, not the resolved runtime classpath.
    HeuristicDiscovery,
}

/// How the classpath was obtained, with caveats.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClasspathSource {
    pub kind: ClasspathSourceKind,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Overall audit verdict. Exit codes: clean 0, conflict 1, incomplete/unusable 2.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClasspathAuditVerdict {
    /// No ABI-conflicting duplicate and no failed resolution.
    Clean,
    /// An ABI-conflicting duplicate, or a query proving shadowing/absence.
    Conflict,
    /// Some entries missing/unreadable and `--allow-missing` not given.
    Incomplete,
    /// No readable classpath entry at all: nothing was audited.
    Unusable,
}

impl ClasspathAuditVerdict {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Conflict => 1,
            Self::Incomplete | Self::Unusable => 2,
        }
    }
}

impl LinkageResolution {
    /// True when the resolution proves a problem: the class is absent, or the winning copy
    /// lacks the member.
    pub fn proves_problem(&self) -> bool {
        !self.class_found || self.winner_has_member == Some(false)
    }
}

impl ClasspathAuditReport {
    /// Compute the verdict; `allow_missing` accepts a partial audit when some entries are readable.
    pub fn compute_verdict(&self, allow_missing: bool) -> ClasspathAuditVerdict {
        if self.readable_entries == 0 {
            ClasspathAuditVerdict::Unusable
        } else if self.incomplete && !allow_missing {
            ClasspathAuditVerdict::Incomplete
        } else if self.conflicting_duplicates > 0
            || self.resolutions.iter().any(LinkageResolution::proves_problem)
        {
            ClasspathAuditVerdict::Conflict
        } else {
            ClasspathAuditVerdict::Clean
        }
    }
}

/// Aggregate duplicates per (winner, shadowed) pair, most severe pair first.
pub fn summarize_duplicate_pairs(duplicates: &[ClasspathDuplicate]) -> Vec<DuplicatePairSummary> {
    let mut pairs: BTreeMap<(usize, usize), DuplicatePairSummary> = BTreeMap::new();
    for dup in duplicates {
        for shadowed in &dup.shadowed {
            let pair = pairs
                .entry((dup.winner.classpath_index, shadowed.classpath_index))
                .or_insert_with(|| DuplicatePairSummary {
                    winner_index: dup.winner.classpath_index,
                    winner_entry: dup.winner.classpath_entry.clone(),
                    shadowed_index: shadowed.classpath_index,
                    shadowed_entry: shadowed.classpath_entry.clone(),
                    duplicates: 0,
                    classes: 0,
                    identical_duplicates: 0,
                    classes_differ: 0,
                    abi_differ: 0,
                    resources_differ: 0,
                    abi_conflict_samples: Vec::new(),
                    differing_samples: Vec::new(),
                });
            pair.duplicates += 1;
            if dup.is_class {
                pair.classes += 1;
            }
            if shadowed.sha256 == dup.winner.sha256 {
                pair.identical_duplicates += 1;
                continue;
            }
            let abi_differs = dup.abi_diff.as_ref().is_some_and(|abi| {
                abi.diffs
                    .iter()
                    .any(|d| d.classpath_entry == shadowed.classpath_entry)
            });
            if dup.is_class {
                pair.classes_differ += 1;
            } else {
                pair.resources_differ += 1;
            }
            if abi_differs {
                pair.abi_differ += 1;
                if pair.abi_conflict_samples.len() < DUPLICATE_PAIR_SAMPLE_LIMIT {
                    pair.abi_conflict_samples.push(dup.resource_path.clone());
                }
            } else if pair.differing_samples.len() < DUPLICATE_PAIR_SAMPLE_LIMIT {
                pair.differing_samples.push(dup.resource_path.clone());
            }
        }
    }
    let mut out: Vec<DuplicatePairSummary> = pairs.into_values().collect();
    out.sort_by(|a, b| {
        b.abi_differ
            .cmp(&a.abi_differ)
            .then((b.classes_differ + b.resources_differ).cmp(&(a.classes_differ + a.resources_differ)))
            .then(a.winner_index.cmp(&b.winner_index))
            .then(a.shadowed_index.cmp(&b.shadowed_index))
    });
    out
}

const OBJECT_INHERITABLE_METHODS: &[(&str, &str, u16)] = &[
    ("getClass", "()Ljava/lang/Class;", 0x0011),
    ("hashCode", "()I", 0x0101),
    ("equals", "(Ljava/lang/Object;)Z", 0x0001),
    ("clone", "()Ljava/lang/Object;", 0x0104),
    ("toString", "()Ljava/lang/String;", 0x0001),
    ("notify", "()V", 0x0011),
    ("notifyAll", "()V", 0x0011),
    ("wait", "()V", 0x0011),
    ("wait", "(J)V", 0x0011),
    ("wait", "(JI)V", 0x0011),
    ("finalize", "()V", 0x0004),
];

fn match_member_in_class_filtered(
    parsed: &ParsedClassFile,
    kind: LinkageErrorKind,
    member_name: &str,
    member_desc: Option<&str>,
    direct_on_queried: bool,
    require_public_instance_methods: bool,
) -> Vec<String> {
    const ACC_PUBLIC: u16 = 0x0001;
    const ACC_PRIVATE: u16 = 0x0002;
    const ACC_STATIC: u16 = 0x0008;
    const ACC_INTERFACE: u16 = 0x0200;

    let mut matches = Vec::new();
    let check_methods = matches!(
        kind,
        LinkageErrorKind::NoSuchMethodError | LinkageErrorKind::MemberLookup
    );
    let check_fields = matches!(
        kind,
        LinkageErrorKind::NoSuchFieldError | LinkageErrorKind::MemberLookup
    );
    let is_iface = (parsed.access_flags & ACC_INTERFACE) != 0;

    if check_methods {
        for m in &parsed.methods {
            if m.name != member_name {
                continue;
            }
            if !direct_on_queried {
                if m.name == "<init>" || m.name == "<clinit>" {
                    continue;
                }
                if (m.access_flags & ACC_PRIVATE) != 0 {
                    continue;
                }
                if is_iface && (m.access_flags & ACC_STATIC) != 0 {
                    continue;
                }
                if require_public_instance_methods
                    && ((m.access_flags & ACC_PUBLIC) == 0 || (m.access_flags & ACC_STATIC) != 0)
                {
                    continue;
                }
            }
            if let Some(desc) = member_desc {
                let desc_ok = if desc.ends_with(')') {
                    m.descriptor.starts_with(desc)
                } else {
                    m.descriptor == desc
                };
                if !desc_ok {
                    continue;
                }
            }
            matches.push(format!("{}{}", m.name, m.descriptor));
        }
    }

    if check_fields {
        for f in &parsed.fields {
            if !direct_on_queried && (f.access_flags & ACC_PRIVATE) != 0 {
                continue;
            }
            if f.name != member_name {
                continue;
            }
            if let Some(desc) = member_desc {
                if f.descriptor != desc {
                    continue;
                }
            }
            matches.push(format!("{}:{}", f.name, f.descriptor));
        }
    }

    matches
}

struct AncestorWalkState<'a> {
    class_index: &'a BTreeMap<ResourcePathKey, Vec<ScannedCopy>>,
    kind: LinkageErrorKind,
    member_name: &'a str,
    member_desc: Option<&'a str>,
    caller_is_interface: bool,
    visiting: BTreeSet<String>,
    visited: BTreeSet<String>,
    matches: Vec<String>,
    uninspectable: BTreeSet<String>,
}

fn parse_expected_class_file(bytes: &[u8], expected_internal_name: &str) -> Option<ParsedClassFile> {
    let parsed = parse_class_file(bytes).ok()?;
    if parsed.this_class != expected_internal_name {
        return None;
    }
    Some(parsed)
}

impl<'a> AncestorWalkState<'a> {
    fn visit_ancestor(&mut self, internal_name: &str, expect_interface: bool) {
        if self.visiting.contains(internal_name) {
            self.uninspectable.insert(internal_name.to_string());
            return;
        }
        if !self.visited.insert(internal_name.to_string()) {
            return;
        }

        let resource_key = ResourcePathKey::Utf8(format!("{internal_name}.class"));
        let Some(copies) = self.class_index.get(&resource_key) else {
            if internal_name == "java/lang/Object" && !expect_interface {
                let check_methods = matches!(
                    self.kind,
                    LinkageErrorKind::NoSuchMethodError | LinkageErrorKind::MemberLookup
                );
                if check_methods {
                    const ACC_PUBLIC: u16 = 0x0001;
                    const ACC_STATIC: u16 = 0x0008;
                    for &(name, desc, flags) in OBJECT_INHERITABLE_METHODS {
                        if name != self.member_name {
                            continue;
                        }
                        if self.caller_is_interface
                            && ((flags & ACC_PUBLIC) == 0 || (flags & ACC_STATIC) != 0)
                        {
                            continue;
                        }
                        if let Some(wanted) = self.member_desc {
                            let ok = if wanted.ends_with(')') {
                                desc.starts_with(wanted)
                            } else {
                                desc == wanted
                            };
                            if !ok {
                                continue;
                            }
                        }
                        self.matches.push(format!("{name}{desc}"));
                    }
                }
            } else {
                self.uninspectable.insert(internal_name.to_string());
            }
            return;
        };

        let Some(winner) = copies.first() else {
            self.uninspectable.insert(internal_name.to_string());
            return;
        };
        let Some(parsed) = parse_expected_class_file(&winner.bytes, internal_name) else {
            self.uninspectable.insert(internal_name.to_string());
            return;
        };

        self.matches.extend(match_member_in_class_filtered(
            &parsed,
            self.kind,
            self.member_name,
            self.member_desc,
            false,
            self.caller_is_interface && internal_name == "java/lang/Object",
        ));

        self.visiting.insert(internal_name.to_string());
        if let Some(ref sup) = parsed.super_class {
            self.visit_ancestor(sup, false);
        }
        for iface in &parsed.interfaces {
            self.visit_ancestor(iface, true);
        }
        self.visiting.remove(internal_name);
    }
}

fn inspect_member_with_inheritance(
    copy: &ScannedCopy,
    expected_internal_name: &str,
    class_index: &BTreeMap<ResourcePathKey, Vec<ScannedCopy>>,
    kind: LinkageErrorKind,
    member_name: &str,
    member_desc: Option<&str>,
) -> (Option<bool>, Vec<String>, Vec<String>) {
    let Some(parsed) = parse_expected_class_file(&copy.bytes, expected_internal_name) else {
        return (
            None,
            Vec::new(),
            vec![format!("class copy in '{}'", copy.classpath_entry)],
        );
    };

    let direct_matches =
        match_member_in_class_filtered(&parsed, kind, member_name, member_desc, true, false);
    if !direct_matches.is_empty() {
        return (Some(true), direct_matches, Vec::new());
    }

    // Constructors and class initializers are never inherited.
    if member_name == "<init>" || member_name == "<clinit>" {
        return (Some(false), Vec::new(), Vec::new());
    }

    const ACC_INTERFACE: u16 = 0x0200;
    let mut state = AncestorWalkState {
        class_index,
        kind,
        member_name,
        member_desc,
        caller_is_interface: (parsed.access_flags & ACC_INTERFACE) != 0,
        visiting: BTreeSet::from([parsed.this_class.clone()]),
        visited: BTreeSet::from([parsed.this_class.clone()]),
        matches: Vec::new(),
        uninspectable: BTreeSet::new(),
    };

    if let Some(ref sup) = parsed.super_class {
        state.visit_ancestor(sup, false);
    }
    for iface in &parsed.interfaces {
        state.visit_ancestor(iface, true);
    }

    let mut deduped = Vec::new();
    for m in state.matches {
        if !deduped.contains(&m) {
            deduped.push(m);
        }
    }

    if !deduped.is_empty() {
        (Some(true), deduped, Vec::new())
    } else if !state.uninspectable.is_empty() {
        (
            None,
            Vec::new(),
            state.uninspectable.into_iter().collect(),
        )
    } else {
        (Some(false), Vec::new(), Vec::new())
    }
}

fn resolve_query(
    query: LinkageQuery,
    class_index: &BTreeMap<ResourcePathKey, Vec<ScannedCopy>>,
    entries_scanned: usize,
    unscanned_entries: usize,
) -> LinkageResolution {
    let internal_name = query.class_name.replace('.', "/");
    let resource_key = ResourcePathKey::Utf8(format!("{internal_name}.class"));
    let Some(copies) = class_index.get(&resource_key) else {
        let caveat = if unscanned_entries > 0 {
            format!(
                " {unscanned_entries} missing/unreadable entry/entries were NOT scanned; the class may be there."
            )
        } else {
            String::new()
        };
        return LinkageResolution {
            diagnosis: format!(
                "Class '{}' not found on any of the {} readable classpath entry/entries.{caveat}",
                query.class_name, entries_scanned
            ),
            query,
            class_found: false,
            occurrences: Vec::new(),
            winner_entry: None,
            winner_has_member: None,
            entries_with_member: Vec::new(),
            entries_without_member: Vec::new(),
        };
    };

    let mut occurrences = Vec::with_capacity(copies.len());
    let mut entries_with_member = Vec::new();
    let mut entries_without_member = Vec::new();
    let mut winner_has_member = None;
    let mut winner_uninspectable = Vec::new();

    for (idx, copy) in copies.iter().enumerate() {
        let is_winner = idx == 0;
        let (has_member, matching_members) = if let Some(ref member_name) = query.member_name {
            let (found_opt, matched, uninspectable) = inspect_member_with_inheritance(
                copy,
                &internal_name,
                class_index,
                query.kind,
                member_name,
                query.member_descriptor.as_deref(),
            );
            match found_opt {
                Some(true) => entries_with_member.push(copy.classpath_entry.clone()),
                Some(false) => entries_without_member.push(copy.classpath_entry.clone()),
                None => {}
            }
            if is_winner {
                winner_has_member = found_opt;
                winner_uninspectable = uninspectable;
            }
            (found_opt, matched)
        } else {
            (None, Vec::new())
        };

        occurrences.push(ClassOccurrence {
            classpath_index: copy.classpath_index,
            classpath_entry: copy.classpath_entry.clone(),
            is_winner,
            has_member,
            matching_members,
        });
    }

    let winner_entry = copies.first().map(|c| c.classpath_entry.clone());
    let member_label = match (&query.member_name, &query.member_descriptor) {
        (Some(name), Some(desc)) if desc.starts_with('(') => format!("{name}{desc}"),
        (Some(name), Some(desc)) => format!("{name}:{desc}"),
        (Some(name), None) => name.clone(),
        (None, _) => String::new(),
    };

    let diagnosis = if query.member_name.is_none() {
        let locations: Vec<&str> = copies.iter().map(|c| c.classpath_entry.as_str()).collect();
        format!(
            "Class '{}' IS present on classpath (winner: '{}'; all locations: [{}]). Check dynamic classloader/context or missing transitive dependencies.",
            query.class_name,
            winner_entry.as_deref().unwrap_or(""),
            locations.join(", ")
        )
    } else if winner_has_member == Some(false) && !entries_with_member.is_empty() {
        format!(
            "Shadowing conflict: '{}' is loaded from winner '{}' which LACKS '{}', shadowing [{}] which HAS it.",
            query.class_name,
            winner_entry.as_deref().unwrap_or(""),
            member_label,
            entries_with_member.join(", ")
        )
    } else if winner_has_member == Some(true) {
        format!(
            "Class '{}' winner '{}' CONTAINS '{}' (check runtime classpath ordering or descriptor).",
            query.class_name,
            winner_entry.as_deref().unwrap_or(""),
            member_label
        )
    } else if winner_has_member.is_none() {
        let missing_ancs = winner_uninspectable.join(", ");
        if entries_with_member.is_empty() {
            format!(
                "Member '{}' on class '{}' winner '{}' is UNKNOWN because required ancestor(s) [{}] could not be inspected.",
                member_label,
                query.class_name,
                winner_entry.as_deref().unwrap_or(""),
                missing_ancs
            )
        } else {
            format!(
                "Member '{}' on class '{}' winner '{}' is UNKNOWN because required ancestor(s) [{}] could not be inspected (shadowed entries [{}] have it).",
                member_label,
                query.class_name,
                winner_entry.as_deref().unwrap_or(""),
                missing_ancs,
                entries_with_member.join(", ")
            )
        }
    } else {
        let locations: Vec<&str> = copies.iter().map(|c| c.classpath_entry.as_str()).collect();
        format!(
            "Class '{}' found in [{}], but NONE contain '{}'.",
            query.class_name,
            locations.join(", "),
            member_label
        )
    };

    LinkageResolution {
        query,
        class_found: true,
        occurrences,
        winner_entry,
        winner_has_member,
        entries_with_member,
        entries_without_member,
        diagnosis,
    }
}

/// Audit a JVM classpath for duplicates, ABI drift, and linkage error resolution.
///
/// When `include_metadata` is `false`, benign metadata entries are excluded from indexing and duplicate checks.
pub fn audit_classpath_with_options(
    entries: &[PathBuf],
    queries: &[String],
    include_metadata: bool,
) -> Result<ClasspathAuditReport> {
    audit_classpath_with_release(entries, queries, include_metadata, None)
}

/// Like [`audit_classpath_with_options`], selecting multi-release JAR class entries up to
/// `target_java_release` (defaults to Java 25 when `None`).
pub fn audit_classpath_with_release(
    entries: &[PathBuf],
    queries: &[String],
    include_metadata: bool,
    target_java_release: Option<u16>,
) -> Result<ClasspathAuditReport> {
    let scan = scan_classpath_with_release(entries, include_metadata, target_java_release);
    let duplicates = duplicates_from_scan(&scan);
    let resources_indexed = scan.class_index.len() + scan.resource_index.len();

    let mut resolutions = Vec::new();
    for raw in queries {
        let query = parse_linkage_error(raw).unwrap_or_else(|| LinkageQuery {
            raw: raw.trim().to_string(),
            kind: LinkageErrorKind::ClassNotFoundException,
            class_name: normalize_binary_class_name(raw),
            member_name: None,
            member_descriptor: None,
        });
        resolutions.push(resolve_query(
            query,
            &scan.class_index,
            scan.readable_entries,
            scan.problems.len(),
        ));
    }

    let duplicate_pairs = summarize_duplicate_pairs(&duplicates);
    let conflicting_duplicates = duplicates
        .iter()
        .filter(|d| d.is_class && d.abi_diff.is_some())
        .count();
    let identical_duplicates = duplicate_pairs.iter().map(|p| p.identical_duplicates).sum();
    let count = |kind| scan.problems.iter().filter(|p| p.problem == kind).count();

    Ok(ClasspathAuditReport {
        entries_scanned: entries.len(),
        resources_indexed,
        duplicates,
        resolutions,
        classpath_entries: entries
            .iter()
            .map(|e| e.to_string_lossy().into_owned())
            .collect(),
        readable_entries: scan.readable_entries,
        missing_entries: count(EntryProblemKind::Missing),
        unreadable_entries: count(EntryProblemKind::Unreadable),
        incomplete: !scan.problems.is_empty() || !scan.notes.is_empty(),
        entry_problems: scan.problems,
        scan_notes: scan.notes,
        duplicate_pairs,
        conflicting_duplicates,
        identical_duplicates,
        classpath_source: None,
        verdict: None,
        fix_hints: Vec::new(),
    })
}

/// Audit a JVM classpath for duplicates, ABI drift, and linkage error resolution.
pub fn audit_classpath(entries: &[PathBuf], queries: &[String]) -> Result<ClasspathAuditReport> {
    audit_classpath_with_options(entries, queries, false)
}

fn collect_jars_in_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut jars = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if ext.eq_ignore_ascii_case("jar") {
                    jars.push(path);
                }
            }
        }
    }
    jars.sort();
    out.extend(jars);
}

fn collect_module_classpath(module_dir: &Path, dirs: &mut Vec<PathBuf>, jars: &mut Vec<PathBuf>) {
    const CLASS_DIRS: &[&str] = &[
        "build/classes/java/main",
        "build/classes/java/test",
        "build/classes/kotlin/main",
        "build/classes/kotlin/test",
        "build/classes/scala/main",
        "build/classes/scala/test",
        "build/resources/main",
        "build/resources/test",
        "target/classes",
        "target/test-classes",
    ];
    for rel in CLASS_DIRS {
        let cand = module_dir.join(rel);
        if cand.is_dir() {
            dirs.push(cand);
        }
    }

    for jar_dir in [
        "build/libs",
        "target",
        "target/dependency",
        "libs",
        "lib",
    ] {
        collect_jars_in_dir(&module_dir.join(jar_dir), jars);
    }
}

/// Discover standard Gradle/Maven compiled classes and JAR directories under `project_dir`.
pub fn discover_project_classpath(project_dir: &Path) -> Vec<PathBuf> {
    if !project_dir.is_dir() {
        return Vec::new();
    }

    let mut dirs = Vec::new();
    let mut jars = Vec::new();
    collect_module_classpath(project_dir, &mut dirs, &mut jars);

    if let Ok(entries) = fs::read_dir(project_dir) {
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|name| {
                            !name.starts_with('.')
                                && !matches!(name, "build" | "target" | "node_modules" | "libs" | "lib")
                        })
                        .unwrap_or(false)
            })
            .collect();
        subdirs.sort();
        for sub in subdirs {
            collect_module_classpath(&sub, &mut dirs, &mut jars);
        }
    }

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for path in dirs.into_iter().chain(jars) {
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

const GRADLE_BUILD_FILES: &[&str] = &[
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "gradle.properties",
    "gradle.lockfile",
    "gradle/libs.versions.toml",
    "gradle/wrapper/gradle-wrapper.properties",
];

const GRADLE_BUILD_LOGIC_DIRS: &[&str] = &["buildSrc", "build-logic"];

fn is_gradle_lockfile_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "gradle.lockfile"
        || (name
            .strip_suffix(".lockfile")
            .is_some_and(|stem| !stem.is_empty())
            && path
                .parent()
                .is_some_and(|p| p.ends_with("gradle/dependency-locks")))
}

fn is_build_logic_output_root(logic_root: &Path, dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !matches!(name, "build" | "target") {
        return false;
    }
    let Some(parent) = dir.parent() else {
        return false;
    };
    let Ok(rel_parent) = parent.strip_prefix(logic_root) else {
        return false;
    };
    if rel_parent
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new("src"))
    {
        return false;
    }
    if parent == logic_root {
        return true;
    }
    [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
        "pom.xml",
    ]
    .iter()
    .any(|f| parent.join(f).is_file())
        || parent.join("src").is_dir()
}

/// Shared classpath archive predicate accepting both `.jar` and `.zip`.
pub(crate) fn is_classpath_archive_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jar") || e.eq_ignore_ascii_case("zip"))
}

fn is_common_local_libs_jar(root: &Path, path: &Path) -> bool {
    if !is_classpath_archive_path(path) {
        return false;
    }
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let Some(rel_parent) = rel.parent() else {
        return false;
    };
    if rel_parent.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(
                "build"
                    | "target"
                    | "src"
                    | ".git"
                    | ".gradle"
                    | ".rewind"
                    | ".rewind-rt"
                    | ".rewind-gradle-home"
                    | "node_modules"
            )
        )
    }) {
        return false;
    }
    rel_parent
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new("libs"))
        || rel_parent
            .file_name()
            .is_some_and(|n| n == std::ffi::OsStr::new("lib"))
}

fn is_gradle_subproject_build_file(root: &Path, path: &Path) -> bool {
    let Some(s) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    s.strip_suffix(".gradle")
        .is_some_and(|stem| !stem.is_empty())
        || s.strip_suffix(".gradle.kts")
            .is_some_and(|stem| !stem.is_empty())
        || matches!(s, "gradle.properties" | "libs.versions.toml")
        || s.ends_with(".versions.toml")
        || is_gradle_lockfile_path(path)
        || is_common_local_libs_jar(root, path)
}

pub(crate) const PROBE_INPUT_INVENTORY_SCHEMA_VERSION: u32 = 3;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct BuildInputInventoryEntry {
    rel_path: String,
    #[serde(default)]
    len: Option<u64>,
    #[serde(default)]
    modified_nanos: Option<i128>,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CachedProbeInputInventory {
    #[serde(default)]
    schema_version: u32,
    probe_sha256: String,
    probe_written_nanos: i128,
    #[serde(default)]
    by_project: BTreeMap<String, Vec<BuildInputInventoryEntry>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    dependency_dir_targets: BTreeMap<String, Vec<crate::gradle::DependencyDirTarget>>,
}

fn system_time_nanos(t: std::time::SystemTime) -> i128 {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn is_valid_sha256_prefixed(digest: Option<&str>) -> bool {
    let Some(raw) = digest else {
        return false;
    };
    let Some(hex_part) = raw.strip_prefix("sha256:") else {
        return false;
    };
    hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_input_inventory_entry(
    root: &Path,
    path: &Path,
    meta: &fs::Metadata,
    modified: std::time::SystemTime,
) -> BuildInputInventoryEntry {
    let raw_rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    let rel_path = if cfg!(windows) {
        raw_rel.replace('\\', "/")
    } else {
        raw_rel.into_owned()
    };
    let sha256 = fs::read(path).ok().map(|bytes| sha256_prefixed(&bytes));
    BuildInputInventoryEntry {
        rel_path,
        len: Some(meta.len()),
        modified_nanos: Some(system_time_nanos(modified)),
        sha256,
    }
}

fn collect_build_inputs_in_tree(
    root: &Path,
    dir: &Path,
    logic_root: Option<&Path>,
    ancestors: &mut BTreeSet<PathBuf>,
    include_file: &dyn Fn(&Path) -> bool,
    out: &mut BTreeMap<String, BuildInputInventoryEntry>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_dir())) {
            let dir_name = entry.file_name();
            let dir_name_str = dir_name.to_str();
            if matches!(
                dir_name_str,
                Some(
                    ".git"
                        | ".gradle"
                        | ".rewind"
                        | ".rewind-rt"
                        | ".rewind-gradle-home"
                        | "node_modules"
                )
            ) {
                continue;
            }
            if matches!(dir_name_str, Some("build" | "target"))
                && logic_root.is_none_or(|lr| is_build_logic_output_root(lr, &path))
            {
                continue;
            }
            let child_logic_root = logic_root.or_else(|| {
                matches!(dir_name_str, Some("buildSrc" | "build-logic")).then_some(path.as_path())
            });
            if let Ok(canon) = fs::canonicalize(&path) {
                if ancestors.insert(canon.clone()) {
                    collect_build_inputs_in_tree(
                        root,
                        &path,
                        child_logic_root,
                        ancestors,
                        include_file,
                        out,
                    );
                    ancestors.remove(&canon);
                }
            }
        } else if (ft.is_file() || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_file())))
            && include_file(&path)
        {
            if let Ok(meta) = fs::metadata(&path) {
                if let Ok(modified) = meta.modified() {
                    let item = build_input_inventory_entry(root, &path, &meta, modified);
                    out.insert(item.rel_path.clone(), item);
                }
            }
        }
    }
}

fn is_excluded_local_jar_dir(canon_root: &Path, canon_dir: &Path) -> bool {
    if let Ok(rel) = canon_dir.strip_prefix(canon_root) {
        rel.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(
                    "build"
                        | "target"
                        | "src"
                        | ".git"
                        | ".gradle"
                        | ".rewind"
                        | ".rewind-rt"
                        | ".rewind-gradle-home"
                        | "node_modules"
                )
            )
        })
    } else {
        canon_dir.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(
                    ".gradle"
                        | ".m2"
                        | ".ivy2"
                        | ".coursier"
                        | "caches"
                        | ".git"
                        | ".rewind"
                        | ".rewind-rt"
                        | ".rewind-gradle-home"
                        | "node_modules"
                )
            )
        }) || matches!(
            canon_dir.file_name().and_then(|n| n.to_str()),
            Some("build" | "target")
        )
    }
}

fn collect_local_jar_parent_dirs(
    canon_root: &Path,
    records: &[&GradleTaskProbeMetadata],
) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    for rec in records {
        for p in &rec.classpath {
            if !is_classpath_archive_path(p) {
                continue;
            }
            let Some(parent) = p.parent() else {
                continue;
            };
            let canon_parent = canonical_or_self(parent);
            if !canon_parent.is_dir() {
                continue;
            }
            if !is_excluded_local_jar_dir(canon_root, &canon_parent) {
                dirs.insert(canon_parent);
            }
        }
    }
    dirs.into_iter().collect()
}

fn collect_dependency_dir_targets(
    records: &[&GradleTaskProbeMetadata],
) -> Vec<crate::gradle::DependencyDirTarget> {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();
    for rec in records {
        if !rec.dependency_dir_targets.is_empty() {
            for target in &rec.dependency_dir_targets {
                let key = (target.path.clone(), target.resolved.clone());
                if seen.insert(key) {
                    targets.push(target.clone());
                }
            }
        } else {
            for dep_dir in &rec.dependency_dirs {
                let resolved = resolve_dep_dir_target(dep_dir);
                let key = (dep_dir.clone(), resolved.clone());
                if seen.insert(key) {
                    targets.push(crate::gradle::DependencyDirTarget {
                        path: dep_dir.clone(),
                        resolved,
                    });
                }
            }
        }
    }
    targets
}

fn collect_dependency_dirs(
    canon_root: &Path,
    records: &[&GradleTaskProbeMetadata],
) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    for rec in records {
        for target in &rec.dependency_dir_targets {
            let cur_resolved = resolve_dep_dir_target(&target.path);
            if !is_excluded_local_jar_dir(canon_root, &cur_resolved) {
                dirs.insert(cur_resolved);
            }
            let orig_resolved = canonical_or_self(&target.resolved);
            if !is_excluded_local_jar_dir(canon_root, &orig_resolved) {
                dirs.insert(orig_resolved);
            }
        }
        for dep_dir in &rec.dependency_dirs {
            let canon_dir = canonical_or_self(dep_dir);
            if !is_excluded_local_jar_dir(canon_root, &canon_dir) {
                dirs.insert(canon_dir);
            }
        }
    }
    dirs.into_iter().collect()
}

fn collect_local_jar_dir_entries(
    canon_root: &Path,
    dir: &Path,
    recursive: bool,
    ancestors: &mut BTreeSet<PathBuf>,
    out: &mut BTreeMap<String, BuildInputInventoryEntry>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if recursive && (ft.is_dir() || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_dir()))) {
            let dir_name = entry.file_name();
            if matches!(
                dir_name.to_str(),
                Some(
                    "build"
                        | "target"
                        | "src"
                        | ".git"
                        | ".gradle"
                        | ".rewind"
                        | ".rewind-rt"
                        | ".rewind-gradle-home"
                        | "node_modules"
                )
            ) {
                continue;
            }
            if let Ok(canon) = fs::canonicalize(&path) {
                if ancestors.insert(canon.clone()) {
                    collect_local_jar_dir_entries(canon_root, &path, true, ancestors, out);
                    ancestors.remove(&canon);
                }
            }
            continue;
        }
        if !is_classpath_archive_path(&path) {
            continue;
        }
        if !(ft.is_file() || (ft.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_file()))) {
            continue;
        }
        if let Ok(meta) = fs::metadata(&path) {
            if let Ok(modified) = meta.modified() {
                let item = build_input_inventory_entry(canon_root, &path, &meta, modified);
                out.insert(item.rel_path.clone(), item);
            }
        }
    }
}

fn collect_gradle_build_inputs(
    root: &Path,
    project: &Path,
    local_jar_dirs: &[PathBuf],
    dep_dirs: &[PathBuf],
) -> BTreeMap<String, BuildInputInventoryEntry> {
    let mut out = BTreeMap::new();
    let mut search_roots = vec![root];
    if project != root {
        search_roots.push(project);
    }

    for dir in &search_roots {
        for rel in GRADLE_BUILD_FILES {
            let candidate = dir.join(rel);
            if let Ok(meta) = fs::metadata(&candidate) {
                if meta.is_file() {
                    if let Ok(modified) = meta.modified() {
                        let item = build_input_inventory_entry(root, &candidate, &meta, modified);
                        out.insert(item.rel_path.clone(), item);
                    }
                }
            }
        }
    }

    for dir in &search_roots {
        for logic_name in GRADLE_BUILD_LOGIC_DIRS {
            let logic_dir = dir.join(logic_name);
            if !logic_dir.is_dir() {
                continue;
            }
            let mut ancestors = BTreeSet::new();
            if let Ok(canon) = fs::canonicalize(&logic_dir) {
                ancestors.insert(canon);
            }
            collect_build_inputs_in_tree(
                root,
                &logic_dir,
                Some(&logic_dir),
                &mut ancestors,
                &|_| true,
                &mut out,
            );
        }
    }

    for dir in &search_roots {
        if *dir != root && dir.starts_with(root) {
            continue;
        }
        let mut ancestors = BTreeSet::new();
        if let Ok(canon) = fs::canonicalize(dir) {
            ancestors.insert(canon);
        }
        collect_build_inputs_in_tree(
            root,
            dir,
            None,
            &mut ancestors,
            &|path| is_gradle_subproject_build_file(root, path),
            &mut out,
        );
    }

    let mut unused_ancestors = BTreeSet::new();
    for dir in local_jar_dirs {
        collect_local_jar_dir_entries(root, dir, false, &mut unused_ancestors, &mut out);
    }
    for dir in dep_dirs {
        if dir.is_dir() {
            let mut ancestors = BTreeSet::new();
            if let Ok(canon) = fs::canonicalize(dir) {
                ancestors.insert(canon);
            }
            collect_local_jar_dir_entries(root, dir, true, &mut ancestors, &mut out);
        }
    }

    out
}

fn probe_inventory_sidecar_path(probe_file: &Path) -> PathBuf {
    let mut os = probe_file.as_os_str().to_os_string();
    os.push(".inputs");
    PathBuf::from(os)
}

fn detect_gradle_build_input_staleness(
    root: &Path,
    probe_file: &Path,
    written_nanos: i128,
    current: &BTreeMap<String, BuildInputInventoryEntry>,
    persisted: &[BuildInputInventoryEntry],
) -> Option<String> {
    for entry in current.values() {
        if entry
            .modified_nanos
            .is_some_and(|mtime| mtime > written_nanos)
        {
            return Some(format!(
                "ignored cached Gradle probe {} because {} changed after it was written",
                probe_file.display(),
                root.join(&entry.rel_path).display()
            ));
        }
    }

    let mut expected = BTreeMap::new();
    for item in persisted {
        let norm = if cfg!(windows) {
            item.rel_path.replace('\\', "/")
        } else {
            item.rel_path.clone()
        };
        if !is_valid_sha256_prefixed(item.sha256.as_deref()) {
            return Some(format!(
                "ignored cached Gradle probe {} because build-input inventory entry {} uses a legacy schema without content SHA-256 digest",
                probe_file.display(),
                root.join(&norm).display()
            ));
        }
        expected.insert(
            norm.clone(),
            BuildInputInventoryEntry {
                rel_path: norm,
                len: item.len,
                modified_nanos: item.modified_nanos,
                sha256: item.sha256.clone(),
            },
        );
    }

    for (rel_path, exp) in &expected {
        let Some(cur) = current.get(rel_path) else {
            return Some(format!(
                "ignored cached Gradle probe {} because {} was deleted after it was written",
                probe_file.display(),
                root.join(rel_path).display()
            ));
        };
        let digest_differs = cur.sha256.as_deref() != exp.sha256.as_deref();
        let len_differs = exp.len.is_some_and(|l| cur.len != Some(l));
        let mtime_differs = exp
            .modified_nanos
            .is_some_and(|m| cur.modified_nanos != Some(m));
        if digest_differs || len_differs || mtime_differs {
            return Some(format!(
                "ignored cached Gradle probe {} because {} changed after it was written",
                probe_file.display(),
                root.join(rel_path).display()
            ));
        }
    }

    for rel_path in current.keys() {
        if !expected.contains_key(rel_path) {
            return Some(format!(
                "ignored cached Gradle probe {} because {} was added after it was written",
                probe_file.display(),
                root.join(rel_path).display()
            ));
        }
    }

    None
}

fn canonical_or_self(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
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
    path.to_path_buf()
}

/// Resolve a dependency directory path to its canonical target, following symlinks even if the
/// final target does not exist (matching Java's `File.getCanonicalPath()`).
pub(crate) fn resolve_dep_dir_target(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut cur = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let Ok(link) = fs::read_link(&cur) else {
                    break;
                };
                cur = if link.is_absolute() {
                    link
                } else if let Some(parent) = cur.parent() {
                    parent.join(link)
                } else {
                    link
                };
            }
            _ => break,
        }
    }
    canonicalize_best_effort(&cur)
}

fn detect_dependency_dir_target_staleness(
    probe_file: &Path,
    expected: &[crate::gradle::DependencyDirTarget],
) -> Option<String> {
    for entry in expected {
        let cur_resolved = resolve_dep_dir_target(&entry.path);
        let expected_resolved = canonicalize_best_effort(&entry.resolved);
        if cur_resolved != expected_resolved {
            return Some(format!(
                "ignored cached Gradle probe {} because dependency directory {} resolved to {} instead of {}",
                probe_file.display(),
                entry.path.display(),
                cur_resolved.display(),
                expected_resolved.display()
            ));
        }
    }
    None
}

/// Persist a versioned build-input inventory (with content SHA-256 digests) as a `.inputs`
/// sidecar next to `probe_file` at probe-production time.
pub(crate) fn persist_cached_gradle_probe_inventory(
    root: &Path,
    probe_file: &Path,
    probe_bytes: &[u8],
    project_dirs: &[&Path],
) -> Result<()> {
    use std::io::Write;
    let canon_root = canonical_or_self(root);
    let written = fs::metadata(probe_file)
        .with_context(|| format!("failed to stat probe file '{}'", probe_file.display()))?
        .modified()
        .with_context(|| format!("failed to read mtime of '{}'", probe_file.display()))?;
    let probe_written_nanos = system_time_nanos(written);
    let probe_sha256 = sha256_prefixed(probe_bytes);

    let records = parse_cached_probe_records(probe_bytes);
    let mut by_project = BTreeMap::new();
    let mut dependency_dir_targets_by_project = BTreeMap::new();
    let targets: Vec<&Path> = if project_dirs.is_empty() {
        vec![canon_root.as_path()]
    } else {
        project_dirs.to_vec()
    };
    for proj_dir in targets {
        let canon_proj = canonical_or_self(proj_dir);
        let project_key = canon_proj.to_string_lossy().into_owned();
        if by_project.contains_key(&project_key) {
            continue;
        }
        let matching_records = probe_records_for_project(&records, &canon_root, &canon_proj);
        let local_jar_dirs = collect_local_jar_parent_dirs(&canon_root, &matching_records);
        let dep_dirs = collect_dependency_dirs(&canon_root, &matching_records);
        let dep_dir_targets = collect_dependency_dir_targets(&matching_records);
        let inputs =
            collect_gradle_build_inputs(&canon_root, &canon_proj, &local_jar_dirs, &dep_dirs);
        for item in inputs.values() {
            if !is_valid_sha256_prefixed(item.sha256.as_deref()) {
                bail!(
                    "failed to compute SHA-256 digest for Gradle build input '{}'",
                    canon_root.join(&item.rel_path).display()
                );
            }
        }
        by_project.insert(project_key.clone(), inputs.into_values().collect());
        if !dep_dir_targets.is_empty() {
            dependency_dir_targets_by_project.insert(project_key, dep_dir_targets);
        }
    }

    let sidecar = CachedProbeInputInventory {
        schema_version: PROBE_INPUT_INVENTORY_SCHEMA_VERSION,
        probe_sha256,
        probe_written_nanos,
        by_project,
        dependency_dir_targets: dependency_dir_targets_by_project,
    };
    let encoded = serde_json::to_vec(&sidecar)?;
    let sidecar_path = probe_inventory_sidecar_path(probe_file);
    let tmp_path = sidecar_path.with_extension(format!("inputs.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let write_res = (|| -> Result<()> {
        options.open(&tmp_path)?.write_all(&encoded)?;
        fs::rename(&tmp_path, &sidecar_path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Validate that `probe_file` has a current-schema `.inputs` sidecar whose content SHA-256
/// digests match the current Gradle build inputs on disk for every probed `project_dir`.
pub(crate) fn cached_gradle_probe_inventory_is_fresh(
    root: &Path,
    probe_file: &Path,
    probe_bytes: &[u8],
    project_dirs: &[&Path],
) -> bool {
    let canon_root = canonical_or_self(root);
    let Ok(written) = fs::metadata(probe_file).and_then(|m| m.modified()) else {
        return false;
    };
    let written_nanos = system_time_nanos(written);
    let probe_sha256 = sha256_prefixed(probe_bytes);
    let sidecar_path = probe_inventory_sidecar_path(probe_file);
    let Ok(raw_sidecar) = fs::read(&sidecar_path) else {
        return false;
    };
    let Ok(inv) = serde_json::from_slice::<CachedProbeInputInventory>(&raw_sidecar) else {
        return false;
    };
    if inv.schema_version != PROBE_INPUT_INVENTORY_SCHEMA_VERSION
        || inv.probe_sha256 != probe_sha256
        || inv.probe_written_nanos != written_nanos
    {
        return false;
    }

    let records = parse_cached_probe_records(probe_bytes);
    let targets: Vec<&Path> = if project_dirs.is_empty() {
        vec![canon_root.as_path()]
    } else {
        project_dirs.to_vec()
    };
    for proj_dir in targets {
        let canon_proj = canonical_or_self(proj_dir);
        let project_key = canon_proj.to_string_lossy().into_owned();
        let Some(persisted) = inv.by_project.get(&project_key) else {
            return false;
        };
        let matching_records = probe_records_for_project(&records, &canon_root, &canon_proj);
        let record_dep_targets = collect_dependency_dir_targets(&matching_records);
        if !record_dep_targets.is_empty() {
            let Some(persisted_targets) = inv.dependency_dir_targets.get(&project_key) else {
                return false;
            };
            if detect_dependency_dir_target_staleness(probe_file, persisted_targets).is_some()
                || detect_dependency_dir_target_staleness(probe_file, &record_dep_targets).is_some()
            {
                return false;
            }
        } else if let Some(persisted_targets) = inv.dependency_dir_targets.get(&project_key) {
            if detect_dependency_dir_target_staleness(probe_file, persisted_targets).is_some() {
                return false;
            }
        }
        let local_jar_dirs = collect_local_jar_parent_dirs(&canon_root, &matching_records);
        let dep_dirs = collect_dependency_dirs(&canon_root, &matching_records);
        let current_inputs =
            collect_gradle_build_inputs(&canon_root, &canon_proj, &local_jar_dirs, &dep_dirs);
        if detect_gradle_build_input_staleness(
            &canon_root,
            probe_file,
            written_nanos,
            &current_inputs,
            persisted.as_slice(),
        )
        .is_some()
        {
            return false;
        }
    }
    true
}

/// The subset of a cached Gradle probe record (`gradle::GradleTaskProbeMetadata`, snake_case JSON)
/// that the audit needs. Decoded locally so older records without task/project fields still parse.
#[derive(Clone, Debug, Default, Deserialize)]
struct GradleTaskProbeMetadata {
    #[serde(default)]
    classpath: Vec<PathBuf>,
    #[serde(default)]
    task_path: Option<String>,
    #[serde(default)]
    project_dir: Option<PathBuf>,
    #[serde(default)]
    dependency_dirs: Vec<PathBuf>,
    #[serde(default)]
    dependency_dir_targets: Vec<crate::gradle::DependencyDirTarget>,
    #[serde(default)]
    build_inputs: Option<Vec<BuildInputInventoryEntry>>,
    #[serde(default)]
    build_inputs_schema_version: Option<u32>,
}

fn parse_cached_probe_records(bytes: &[u8]) -> Vec<GradleTaskProbeMetadata> {
    if let Ok(list) = serde_json::from_slice::<Vec<GradleTaskProbeMetadata>>(bytes) {
        return list;
    }
    // Older cache entries hold a single record.
    serde_json::from_slice::<GradleTaskProbeMetadata>(bytes)
        .map(|r| vec![r])
        .unwrap_or_default()
}

fn probe_records_for_project<'a>(
    records: &'a [GradleTaskProbeMetadata],
    canon_root: &Path,
    canon_proj: &Path,
) -> Vec<&'a GradleTaskProbeMetadata> {
    records
        .iter()
        .filter(|r| !r.classpath.is_empty())
        .filter(|r| match &r.project_dir {
            Some(dir) => canonical_or_self(dir) == canon_proj,
            None => canon_root == canon_proj,
        })
        .collect()
}

/// Look for a resolved `Test` task runtime classpath for `project_dir` cached by an earlier Gradle
/// probe (`rewind check` writes `.rewind-rt/cache/classpath/<key>.json` at the Gradle root). Never
/// launches Gradle. Probes lacking a current-schema build-input inventory (`.inputs` sidecar or
/// embedded `build_inputs` with SHA-256 digests) or with altered build inputs are ignored.
fn find_cached_gradle_probe(
    project_dir: &Path,
    notes: &mut Vec<String>,
) -> Option<(GradleTaskProbeMetadata, PathBuf)> {
    let project = canonical_or_self(project_dir);
    let project_key = project.to_string_lossy().into_owned();
    for root in project.ancestors() {
        let cache_dir = root.join(".rewind-rt/cache/classpath");
        let Ok(read_dir) = fs::read_dir(&cache_dir) else {
            continue;
        };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = read_dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (written, file) in files {
            let Ok(bytes) = fs::read(&file) else { continue };
            let records = parse_cached_probe_records(&bytes);
            let mut matching: Vec<_> = records
                .into_iter()
                .filter(|r| !r.classpath.is_empty())
                .filter(|r| match &r.project_dir {
                    Some(dir) => canonical_or_self(dir) == project,
                    None => root == project,
                })
                .collect();
            if matching.is_empty() {
                continue;
            }
            let (local_jar_dirs, dep_dirs, record_dep_targets) = {
                let refs: Vec<&GradleTaskProbeMetadata> = matching.iter().collect();
                (
                    collect_local_jar_parent_dirs(root, &refs),
                    collect_dependency_dirs(root, &refs),
                    collect_dependency_dir_targets(&refs),
                )
            };
            let is_test = |r: &GradleTaskProbeMetadata| {
                r.task_path
                    .as_deref()
                    .is_some_and(|t| t == "test" || t.ends_with(":test"))
            };
            let pick = matching.iter().position(is_test).unwrap_or(0);
            let chosen = matching.swap_remove(pick);

            let written_nanos = system_time_nanos(written);
            let probe_sha256 = sha256_prefixed(&bytes);
            let current_inputs =
                collect_gradle_build_inputs(root, &project, &local_jar_dirs, &dep_dirs);

            if let Some(embedded) = chosen.build_inputs.as_deref() {
                if let Some(ver) = chosen.build_inputs_schema_version {
                    if ver != PROBE_INPUT_INVENTORY_SCHEMA_VERSION {
                        notes.push(format!(
                            "ignored cached Gradle probe {} because its embedded build-input inventory uses legacy schema version {ver}; re-run `rewind check` to refresh",
                            file.display()
                        ));
                        continue;
                    }
                } else if embedded.is_empty() {
                    notes.push(format!(
                        "ignored cached Gradle probe {} because its embedded build-input inventory is empty without a schema version; re-run `rewind check` to refresh",
                        file.display()
                    ));
                    continue;
                }
                if let Some(stale_note) =
                    detect_dependency_dir_target_staleness(&file, &record_dep_targets)
                {
                    notes.push(stale_note);
                    continue;
                }
                if let Some(stale_note) = detect_gradle_build_input_staleness(
                    root,
                    &file,
                    written_nanos,
                    &current_inputs,
                    embedded,
                ) {
                    notes.push(stale_note);
                    continue;
                }
                return Some((chosen, file));
            }

            let sidecar_path = probe_inventory_sidecar_path(&file);
            let Ok(raw_sidecar) = fs::read(&sidecar_path) else {
                notes.push(format!(
                    "ignored cached Gradle probe {} because it has no build-input inventory; re-run `rewind check` to refresh",
                    file.display()
                ));
                continue;
            };
            let Ok(sidecar) = serde_json::from_slice::<CachedProbeInputInventory>(&raw_sidecar)
            else {
                notes.push(format!(
                    "ignored cached Gradle probe {} because its build-input inventory sidecar uses an unreadable or legacy schema; re-run `rewind check` to refresh",
                    file.display()
                ));
                continue;
            };
            if sidecar.schema_version != PROBE_INPUT_INVENTORY_SCHEMA_VERSION {
                notes.push(format!(
                    "ignored cached Gradle probe {} because its build-input inventory sidecar uses legacy schema version {}; re-run `rewind check` to refresh",
                    file.display(),
                    sidecar.schema_version
                ));
                continue;
            }
            if sidecar.probe_sha256 != probe_sha256 || sidecar.probe_written_nanos != written_nanos
            {
                notes.push(format!(
                    "ignored cached Gradle probe {} because its build-input inventory sidecar does not match the probe file; re-run `rewind check` to refresh",
                    file.display()
                ));
                continue;
            }
            let Some(persisted_slice) = sidecar.by_project.get(&project_key).map(Vec::as_slice)
            else {
                notes.push(format!(
                    "ignored cached Gradle probe {} because its build-input inventory has no entry for {}; re-run `rewind check` to refresh",
                    file.display(),
                    project.display()
                ));
                continue;
            };

            if !record_dep_targets.is_empty() {
                let Some(persisted_targets) = sidecar.dependency_dir_targets.get(&project_key) else {
                    notes.push(format!(
                        "ignored cached Gradle probe {} because its build-input inventory lacks dependency directory targets; re-run `rewind check` to refresh",
                        file.display()
                    ));
                    continue;
                };
                if let Some(stale_note) =
                    detect_dependency_dir_target_staleness(&file, persisted_targets)
                {
                    notes.push(stale_note);
                    continue;
                }
                if let Some(stale_note) =
                    detect_dependency_dir_target_staleness(&file, &record_dep_targets)
                {
                    notes.push(stale_note);
                    continue;
                }
            } else if let Some(persisted_targets) = sidecar.dependency_dir_targets.get(&project_key) {
                if let Some(stale_note) =
                    detect_dependency_dir_target_staleness(&file, persisted_targets)
                {
                    notes.push(stale_note);
                    continue;
                }
            }

            if let Some(stale_note) = detect_gradle_build_input_staleness(
                root,
                &file,
                written_nanos,
                &current_inputs,
                persisted_slice,
            ) {
                notes.push(stale_note);
                continue;
            }

            return Some((chosen, file));
        }
    }
    None
}

/// Build-tool coordinates guessed from a classpath JAR path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactCoordinates {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `gradle` (from the Gradle module cache), `maven` (from `~/.m2/repository`), or `file_name`.
    pub origin: String,
}

/// Derive `group:name:version` from a JAR path in the Gradle module cache
/// (`files-2.1/<group>/<name>/<version>/<hash>/<file>`) or a Maven repository
/// (`.m2/repository/<group path>/<name>/<version>/<file>`), else `name` and `version` from a
/// `name-version.jar` file name. Directories and other files yield `None`.
pub fn artifact_coordinates(entry: &str) -> Option<ArtifactCoordinates> {
    let norm = entry.replace('\\', "/");
    if !norm.to_ascii_lowercase().ends_with(".jar") {
        return None;
    }
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = parts.iter().position(|p| *p == "files-2.1") {
        if parts.len() == pos + 6 {
            return Some(ArtifactCoordinates {
                group: Some(parts[pos + 1].to_string()),
                name: parts[pos + 2].to_string(),
                version: Some(parts[pos + 3].to_string()),
                origin: "gradle".to_string(),
            });
        }
    }
    if let Some(pos) = parts
        .windows(2)
        .position(|w| w[0] == ".m2" && w[1] == "repository")
    {
        let rest = &parts[pos + 2..];
        if rest.len() >= 4 {
            let n = rest.len();
            return Some(ArtifactCoordinates {
                group: Some(rest[..n - 3].join(".")),
                name: rest[n - 3].to_string(),
                version: Some(rest[n - 2].to_string()),
                origin: "maven".to_string(),
            });
        }
    }
    let file = parts.last()?;
    let stem = &file[..file.len() - 4];
    let bytes = stem.as_bytes();
    let split = (1..bytes.len()).find(|&i| bytes[i - 1] == b'-' && bytes[i].is_ascii_digit());
    let (name, version) = match split {
        Some(i) => (&stem[..i - 1], Some(stem[i..].to_string())),
        None => (stem, None),
    };
    Some(ArtifactCoordinates {
        group: None,
        name: name.to_string(),
        version,
        origin: "file_name".to_string(),
    })
}

/// Resolve the classpath to audit for `project_dir` without launching a build tool: the cached
/// resolved Gradle test runtime classpath when one exists and is current, else heuristic
/// discovery from build output directories ([`discover_project_classpath`]).
pub fn resolve_project_classpath(project_dir: &Path) -> (Vec<PathBuf>, ClasspathSource) {
    let mut notes = Vec::new();
    if let Some((probe, file)) = find_cached_gradle_probe(project_dir, &mut notes) {
        let task = probe.task_path.clone();
        return (
            probe.classpath,
            ClasspathSource {
                kind: ClasspathSourceKind::CachedGradleProbe,
                description: format!(
                    "resolved runtime classpath of Gradle task {} cached by an earlier `rewind check` probe",
                    task.as_deref().unwrap_or("<test>")
                ),
                cache_file: Some(file.to_string_lossy().into_owned()),
                task_path: task,
                notes,
            },
        );
    }
    notes.push(
        "pass the real runtime classpath with --cp, or run `rewind check` in this Gradle project once to cache its resolved test runtime classpath"
            .to_string(),
    );
    (
        discover_project_classpath(project_dir),
        ClasspathSource {
            kind: ClasspathSourceKind::HeuristicDiscovery,
            description: format!(
                "heuristic discovery from build output directories under {} (build/classes, build/resources, build/libs, target, lib, libs), not the resolved runtime classpath",
                project_dir.display()
            ),
            cache_file: None,
            task_path: None,
            notes,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact_diff::crc32_ieee;
    use tempfile::tempdir;

    #[derive(Clone, Copy)]
    struct MemberSpec<'a> {
        access_flags: u16,
        name: &'a str,
        descriptor: &'a str,
    }

    /// Build a valid JVM `.class` binary (major 61 / Java 17) including Long & Double CP entries
    /// to verify 2-slot constant pool parsing.
    fn build_minimal_class(
        this_class: &str,
        super_class: &str,
        interfaces: &[&str],
        fields: &[MemberSpec<'_>],
        methods: &[MemberSpec<'_>],
        include_wide_cp_slots: bool,
    ) -> Vec<u8> {
        build_minimal_class_with_flags(
            0x0021, // ACC_PUBLIC | ACC_SUPER
            this_class,
            super_class,
            interfaces,
            fields,
            methods,
            include_wide_cp_slots,
        )
    }

    fn build_minimal_class_with_flags(
        class_access_flags: u16,
        this_class: &str,
        super_class: &str,
        interfaces: &[&str],
        fields: &[MemberSpec<'_>],
        methods: &[MemberSpec<'_>],
        include_wide_cp_slots: bool,
    ) -> Vec<u8> {
        struct CpBuilder {
            bytes: Vec<u8>,
            next_idx: u16,
        }
        impl CpBuilder {
            fn add_utf8(&mut self, s: &str) -> u16 {
                let idx = self.next_idx;
                self.next_idx += 1;
                self.bytes.push(1u8); // CONSTANT_Utf8
                let b = s.as_bytes();
                self.bytes.extend_from_slice(&(b.len() as u16).to_be_bytes());
                self.bytes.extend_from_slice(b);
                idx
            }
            fn add_class(&mut self, name: &str) -> u16 {
                let name_idx = self.add_utf8(name);
                let idx = self.next_idx;
                self.next_idx += 1;
                self.bytes.push(7u8); // CONSTANT_Class
                self.bytes.extend_from_slice(&name_idx.to_be_bytes());
                idx
            }
        }

        let mut cp = CpBuilder {
            bytes: Vec::new(),
            next_idx: 1,
        };

        if include_wide_cp_slots {
            // CONSTANT_Long (tag 5) consumes 2 CP indices!
            cp.bytes.push(5u8);
            cp.bytes.extend_from_slice(&42i64.to_be_bytes());
            cp.next_idx += 2;
            // CONSTANT_Double (tag 6) consumes 2 CP indices!
            cp.bytes.push(6u8);
            cp.bytes.extend_from_slice(&3.14f64.to_bits().to_be_bytes());
            cp.next_idx += 2;
        }

        let this_cp = cp.add_class(this_class);
        let super_cp = if super_class.is_empty() {
            0
        } else {
            cp.add_class(super_class)
        };

        let mut iface_cps = Vec::new();
        for iface in interfaces {
            iface_cps.push(cp.add_class(iface));
        }

        let mut field_entries = Vec::new();
        for f in fields {
            let n = cp.add_utf8(f.name);
            let d = cp.add_utf8(f.descriptor);
            field_entries.push((f.access_flags, n, d));
        }

        let mut method_entries = Vec::new();
        for m in methods {
            let n = cp.add_utf8(m.name);
            let d = cp.add_utf8(m.descriptor);
            method_entries.push((m.access_flags, n, d));
        }

        let mut out = Vec::new();
        out.extend_from_slice(&CLASSFILE_MAGIC.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // minor
        out.extend_from_slice(&61u16.to_be_bytes()); // major (Java 17)
        out.extend_from_slice(&cp.next_idx.to_be_bytes()); // constant_pool_count
        out.extend_from_slice(&cp.bytes);

        out.extend_from_slice(&class_access_flags.to_be_bytes());
        out.extend_from_slice(&this_cp.to_be_bytes());
        out.extend_from_slice(&super_cp.to_be_bytes());

        out.extend_from_slice(&(iface_cps.len() as u16).to_be_bytes());
        for ic in iface_cps {
            out.extend_from_slice(&ic.to_be_bytes());
        }

        out.extend_from_slice(&(field_entries.len() as u16).to_be_bytes());
        for (flags, n, d) in field_entries {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n.to_be_bytes());
            out.extend_from_slice(&d.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
        }

        out.extend_from_slice(&(method_entries.len() as u16).to_be_bytes());
        for (flags, n, d) in method_entries {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n.to_be_bytes());
            out.extend_from_slice(&d.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
        }

        out.extend_from_slice(&0u16.to_be_bytes()); // class attributes_count
        out
    }

    fn build_stored_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data) in entries {
            let crc = crc32_ieee(data);
            let lfh_off = out.len() as u32;
            let nb = name.as_bytes();

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0x5821u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(nb);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&0x031Eu16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0x0800u16.to_le_bytes());
            cd.extend_from_slice(&0x5821u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&lfh_off.to_le_bytes());
            cd.extend_from_slice(nb);
        }
        let cd_off = out.len() as u32;
        let cd_sz = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_sz.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn parses_class_file_with_long_and_double_two_slot_cp_entries() {
        let bytes = build_minimal_class(
            "com/example/Widget",
            "java/lang/Object",
            &["java/io/Serializable"],
            &[MemberSpec {
                access_flags: 0x0019, // public static final
                name: "VERSION",
                descriptor: "I",
            }],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "<init>",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "render",
                    descriptor: "(Ljava/lang/String;)I",
                },
            ],
            true,
        );
        let parsed = parse_class_file(&bytes).unwrap();
        assert_eq!(parsed.major_version, 61);
        assert_eq!(parsed.this_class, "com/example/Widget");
        assert_eq!(parsed.super_class.as_deref(), Some("java/lang/Object"));
        assert_eq!(parsed.interfaces, vec!["java/io/Serializable"]);
        assert_eq!(parsed.fields.len(), 1);
        assert_eq!(parsed.fields[0].name, "VERSION");
        assert_eq!(parsed.fields[0].descriptor, "I");
        assert_eq!(parsed.methods.len(), 2);
        assert_eq!(parsed.methods[1].name, "render");
        assert_eq!(parsed.methods[1].descriptor, "(Ljava/lang/String;)I");
    }

    #[test]
    fn parses_all_linkage_error_formats() {
        let q1 = parse_linkage_error(
            "java.lang.NoSuchMethodError: com.example.Service.run(Ljava/lang/String;)V",
        )
        .unwrap();
        assert_eq!(q1.kind, LinkageErrorKind::NoSuchMethodError);
        assert_eq!(q1.class_name, "com.example.Service");
        assert_eq!(q1.member_name.as_deref(), Some("run"));
        assert_eq!(
            q1.member_descriptor.as_deref(),
            Some("(Ljava/lang/String;)V")
        );

        let q2 = parse_linkage_error(
            "Exception in thread \"main\" java.lang.NoSuchMethodError: 'void com.example.Service.run(java.lang.String, int)'",
        )
        .unwrap();
        assert_eq!(q2.kind, LinkageErrorKind::NoSuchMethodError);
        assert_eq!(q2.class_name, "com.example.Service");
        assert_eq!(q2.member_name.as_deref(), Some("run"));
        assert_eq!(
            q2.member_descriptor.as_deref(),
            Some("(Ljava/lang/String;I)V")
        );

        let q3 = parse_linkage_error("java.lang.NoSuchFieldError: com.example.Service.FLAG")
            .unwrap();
        assert_eq!(q3.kind, LinkageErrorKind::NoSuchFieldError);
        assert_eq!(q3.class_name, "com.example.Service");
        assert_eq!(q3.member_name.as_deref(), Some("FLAG"));
        assert_eq!(q3.member_descriptor, None);

        let q4 = parse_linkage_error(
            "java.lang.NoSuchFieldError: Class com.example.Service does not have member field 'int FLAG'",
        )
        .unwrap();
        assert_eq!(q4.kind, LinkageErrorKind::NoSuchFieldError);
        assert_eq!(q4.class_name, "com.example.Service");
        assert_eq!(q4.member_name.as_deref(), Some("FLAG"));
        assert_eq!(q4.member_descriptor.as_deref(), Some("I"));

        let q5 = parse_linkage_error("java.lang.ClassNotFoundException: com.example.Missing")
            .unwrap();
        assert_eq!(q5.kind, LinkageErrorKind::ClassNotFoundException);
        assert_eq!(q5.class_name, "com.example.Missing");

        let q6 = parse_linkage_error("java.lang.NoClassDefFoundError: com/example/Missing")
            .unwrap();
        assert_eq!(q6.kind, LinkageErrorKind::NoClassDefFoundError);
        assert_eq!(q6.class_name, "com.example.Missing");

        let q7 = parse_linkage_error("com.example.Service#run").unwrap();
        assert_eq!(q7.kind, LinkageErrorKind::MemberLookup);
        assert_eq!(q7.class_name, "com.example.Service");
        assert_eq!(q7.member_name.as_deref(), Some("run"));
    }

    #[test]
    fn detects_duplicates_abi_diff_and_resolves_linkage_errors_across_jars() {
        let dir = tempdir().unwrap();

        // Older v1 JAR (winner on classpath, lacks newMethod and NEW_FIELD)
        let cls_v1 = build_minimal_class(
            "com/acme/Api",
            "java/lang/Object",
            &[],
            &[MemberSpec {
                access_flags: 0x0019,
                name: "OLD_FIELD",
                descriptor: "I",
            }],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "oldMethod",
                descriptor: "()V",
            }],
            true,
        );

        // Newer v2 JAR (shadowed on classpath, has newMethod and NEW_FIELD)
        let cls_v2 = build_minimal_class(
            "com/acme/Api",
            "java/lang/Object",
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0019,
                    name: "OLD_FIELD",
                    descriptor: "I",
                },
                MemberSpec {
                    access_flags: 0x0019,
                    name: "NEW_FIELD",
                    descriptor: "Ljava/lang/String;",
                },
            ],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "oldMethod",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "newMethod",
                    descriptor: "(I)Ljava/lang/String;",
                },
            ],
            false,
        );

        let jar_v1 = dir.path().join("api-1.0.jar");
        let jar_v2 = dir.path().join("api-2.0.jar");
        fs::write(
            &jar_v1,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
                ("com/acme/Api.class", &cls_v1),
                ("config.properties", b"mode=v1\n"),
            ]),
        )
        .unwrap();
        fs::write(
            &jar_v2,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 2.0\n"),
                ("com/acme/Api.class", &cls_v2),
                ("config.properties", b"mode=v2\n"),
            ]),
        )
        .unwrap();

        let entries = vec![jar_v1.clone(), jar_v2.clone()];
        let dups = detect_classpath_duplicates(&entries).unwrap();
        // META-INF/MANIFEST.MF must be excluded!
        assert_eq!(dups.len(), 2);
        assert_eq!(dups[0].resource_path, "com/acme/Api.class");
        assert!(dups[0].is_class);
        assert!(dups[0].bytes_differ);
        assert_eq!(dups[0].winner.classpath_entry, jar_v1.to_string_lossy());
        assert_eq!(dups[0].shadowed.len(), 1);
        assert_eq!(dups[0].shadowed[0].classpath_entry, jar_v2.to_string_lossy());

        let abi = dups[0].abi_diff.as_ref().expect("expected ABI diff");
        assert_eq!(abi.diffs[0].missing_methods, vec!["newMethod(I)Ljava/lang/String;"]);
        assert_eq!(
            abi.diffs[0].missing_fields,
            vec!["NEW_FIELD:Ljava/lang/String;"]
        );

        assert_eq!(dups[1].resource_path, "config.properties");
        assert!(!dups[1].is_class);
        assert!(dups[1].bytes_differ);

        let queries = vec![
            "java.lang.NoSuchMethodError: 'java.lang.String com.acme.Api.newMethod(int)'".to_string(),
            "java.lang.NoSuchFieldError: com.acme.Api.NEW_FIELD".to_string(),
            "java.lang.ClassNotFoundException: com.acme.DoesNotExist".to_string(),
            "com.acme.Api#oldMethod".to_string(),
        ];
        let report = audit_classpath(&entries, &queries).unwrap();
        assert_eq!(report.resolutions.len(), 4);

        // NoSuchMethodError resolution pinpoints jar_v1 lacks it while jar_v2 has it
        let r_method = &report.resolutions[0];
        assert!(r_method.class_found);
        assert_eq!(r_method.winner_has_member, Some(false));
        assert_eq!(r_method.entries_with_member, vec![jar_v2.to_string_lossy()]);
        assert_eq!(r_method.entries_without_member, vec![jar_v1.to_string_lossy()]);
        assert!(r_method.diagnosis.contains("Shadowing conflict"));

        // NoSuchFieldError resolution pinpoints jar_v1 lacks it while jar_v2 has it
        let r_field = &report.resolutions[1];
        assert!(r_field.class_found);
        assert_eq!(r_field.winner_has_member, Some(false));
        assert_eq!(r_field.entries_with_member, vec![jar_v2.to_string_lossy()]);

        // ClassNotFoundException reports class missing everywhere
        let r_cnf = &report.resolutions[2];
        assert!(!r_cnf.class_found);
        assert!(r_cnf.occurrences.is_empty());

        // MemberLookup finds oldMethod in both JARs
        let r_lookup = &report.resolutions[3];
        assert_eq!(r_lookup.winner_has_member, Some(true));
        assert_eq!(r_lookup.entries_with_member.len(), 2);
    }

    #[test]
    fn discovers_gradle_and_maven_project_classpath() {
        let dir = tempdir().unwrap();
        let gradle_classes = dir.path().join("build/classes/java/main");
        let gradle_libs = dir.path().join("build/libs");
        let sub_classes = dir.path().join("submod/target/classes");
        fs::create_dir_all(&gradle_classes).unwrap();
        fs::create_dir_all(&gradle_libs).unwrap();
        fs::create_dir_all(&sub_classes).unwrap();
        let lib_jar = gradle_libs.join("app.jar");
        fs::write(&lib_jar, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();

        let discovered = discover_project_classpath(dir.path());
        assert!(discovered.contains(&gradle_classes));
        assert!(discovered.contains(&sub_classes));
        assert!(discovered.contains(&lib_jar));
    }

    #[test]
    fn scans_directories_and_resolves_no_class_def_found_error() {
        let dir = tempdir().unwrap();
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/acme")).unwrap();
        let cls_dir_bytes = build_minimal_class(
            "com/acme/Helper",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "help",
                descriptor: "()V",
            }],
            false,
        );
        fs::write(classes_dir.join("com/acme/Helper.class"), &cls_dir_bytes).unwrap();

        let jar_bytes = build_stored_jar(&[("com/acme/Helper.class", &cls_dir_bytes)]);
        let helper_jar = dir.path().join("helper.jar");
        fs::write(&helper_jar, jar_bytes).unwrap();

        let entries = vec![classes_dir.clone(), helper_jar.clone()];
        let report = audit_classpath(
            &entries,
            &["java.lang.NoClassDefFoundError: com/acme/Helper".to_string()],
        )
        .unwrap();

        assert_eq!(report.duplicates.len(), 1);
        assert_eq!(report.duplicates[0].resource_path, "com/acme/Helper.class");
        assert!(!report.duplicates[0].bytes_differ);
        assert!(report.duplicates[0].abi_diff.is_none());

        assert_eq!(report.resolutions.len(), 1);
        assert!(report.resolutions[0].class_found);
        assert_eq!(report.resolutions[0].occurrences.len(), 2);
        assert_eq!(
            report.resolutions[0].winner_entry.as_deref(),
            Some(classes_dir.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn filters_benign_metadata_by_default_and_includes_when_opted_in() {
        let dir = tempdir().unwrap();
        let jar_a = dir.path().join("lib-a.jar");
        let jar_b = dir.path().join("lib-b.jar");

        let cls_a = build_minimal_class("com/acme/Real", "java/lang/Object", &[], &[], &[], false);
        let cls_b = build_minimal_class("com/acme/Real", "java/lang/Object", &[], &[], &[], true);

        fs::write(
            &jar_a,
            build_stored_jar(&[
                ("module-info.class", b"\xCA\xFE\xBA\xBEmod1"),
                ("META-INF/LICENSE.txt", b"Apache 2.0"),
                ("META-INF/NOTICE.txt", b"Notice A"),
                ("META-INF/DEPENDENCIES", b"Deps A"),
                ("COPYRIGHT.txt", b"Copyright A"),
                ("LICENSE.md", b"MIT A"),
                ("NOTICE", b"Notice root A"),
                ("DEPENDENCIES", b"Root deps A"),
                ("com/acme/Real.class", &cls_a),
                ("shared.properties", b"a=1"),
            ]),
        )
        .unwrap();
        fs::write(
            &jar_b,
            build_stored_jar(&[
                ("module-info.class", b"\xCA\xFE\xBA\xBEmod2"),
                ("META-INF/LICENSE.txt", b"MIT"),
                ("META-INF/NOTICE.txt", b"Notice B"),
                ("META-INF/DEPENDENCIES", b"Deps B"),
                ("COPYRIGHT.txt", b"Copyright B"),
                ("LICENSE.md", b"MIT B"),
                ("NOTICE", b"Notice root B"),
                ("DEPENDENCIES", b"Root deps B"),
                ("com/acme/Real.class", &cls_b),
                ("shared.properties", b"b=2"),
            ]),
        )
        .unwrap();

        let entries = vec![jar_a, jar_b];

        // Default excludes all benign metadata while keeping real class/resource duplicates.
        let default_dups = detect_classpath_duplicates(&entries).unwrap();
        let default_paths: Vec<&str> = default_dups
            .iter()
            .map(|d| d.resource_path.as_str())
            .collect();
        assert_eq!(default_paths, vec!["com/acme/Real.class", "shared.properties"]);

        let default_report = audit_classpath(&entries, &[]).unwrap();
        assert_eq!(default_report.duplicates.len(), 2);

        // Opt-in reports all metadata duplicates too.
        let all_dups = detect_classpath_duplicates_with_options(&entries, true).unwrap();
        let all_paths: Vec<&str> = all_dups.iter().map(|d| d.resource_path.as_str()).collect();
        for expected in [
            "module-info.class",
            "META-INF/LICENSE.txt",
            "META-INF/NOTICE.txt",
            "META-INF/DEPENDENCIES",
            "COPYRIGHT.txt",
            "LICENSE.md",
            "NOTICE",
            "DEPENDENCIES",
            "com/acme/Real.class",
            "shared.properties",
        ] {
            assert!(
                all_paths.contains(&expected),
                "expected '{expected}' in include_metadata=true duplicates: {all_paths:?}"
            );
        }

        let all_report = audit_classpath_with_options(&entries, &[], true).unwrap();
        assert_eq!(all_report.duplicates.len(), 10);
    }

    fn api_class(methods: &[&str]) -> Vec<u8> {
        let specs: Vec<MemberSpec<'_>> = methods
            .iter()
            .map(|m| MemberSpec {
                access_flags: 0x0001,
                name: m,
                descriptor: "()V",
            })
            .collect();
        build_minimal_class("com/acme/Api", "java/lang/Object", &[], &[], &specs, false)
    }

    #[test]
    fn missing_entry_is_reported_and_makes_audit_incomplete() {
        let dir = tempdir().unwrap();
        let jar = dir.path().join("api-1.0.jar");
        fs::write(&jar, build_stored_jar(&[("com/acme/Api.class", &api_class(&["a"]))])).unwrap();
        let missing = dir.path().join("not-built/classes");
        let entries = vec![jar.clone(), missing.clone()];

        let report = audit_classpath(&entries, &[]).unwrap();
        assert_eq!(report.entries_scanned, 2);
        assert_eq!(report.readable_entries, 1);
        assert_eq!(report.missing_entries, 1);
        assert_eq!(report.unreadable_entries, 0);
        assert!(report.incomplete);
        assert_eq!(report.entry_problems.len(), 1);
        assert_eq!(report.entry_problems[0].classpath_index, 1);
        assert_eq!(report.entry_problems[0].problem, EntryProblemKind::Missing);
        assert_eq!(
            report.entry_problems[0].classpath_entry,
            missing.to_string_lossy()
        );
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Incomplete);
        assert_eq!(report.compute_verdict(false).exit_code(), 2);
        assert_eq!(report.compute_verdict(true), ClasspathAuditVerdict::Clean);

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["missingEntries"], 1);
        assert_eq!(json["unreadableEntries"], 0);
        assert_eq!(json["incomplete"], true);
        assert_eq!(json["entryProblems"][0]["problem"], "missing");

        // A class absent from the readable entries is not proven absent from the missing one.
        let q = audit_classpath(&entries, &["java.lang.ClassNotFoundException: com.acme.Gone".into()])
            .unwrap();
        assert!(q.resolutions[0].diagnosis.contains("1 readable"));
        assert!(q.resolutions[0].diagnosis.contains("NOT scanned"));
    }

    #[test]
    fn all_entries_missing_is_unusable_even_with_allow_missing() {
        let entries = vec![
            PathBuf::from("/nonexistent/rewind-test/a.jar"),
            PathBuf::from("/nonexistent/rewind-test/b.jar"),
        ];
        let report = audit_classpath(&entries, &[]).unwrap();
        assert_eq!(report.readable_entries, 0);
        assert_eq!(report.missing_entries, 2);
        assert_eq!(report.resources_indexed, 0);
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Unusable);
        assert_eq!(report.compute_verdict(true), ClasspathAuditVerdict::Unusable);
        assert_eq!(report.compute_verdict(true).exit_code(), 2);

        let empty = audit_classpath(&[], &[]).unwrap();
        assert_eq!(empty.compute_verdict(true), ClasspathAuditVerdict::Unusable);
    }

    #[test]
    fn truncated_jar_is_unreadable_not_dropped_or_fatal() {
        let dir = tempdir().unwrap();
        let good = dir.path().join("good.jar");
        let jar_bytes = build_stored_jar(&[("com/acme/Api.class", &api_class(&["a"]))]);
        fs::write(&good, &jar_bytes).unwrap();
        let truncated = dir.path().join("truncated.jar");
        fs::write(&truncated, &jar_bytes[..jar_bytes.len() / 2]).unwrap();
        let not_jar = dir.path().join("notes.txt");
        fs::write(&not_jar, b"hello").unwrap();

        let entries = vec![good.clone(), truncated.clone(), not_jar.clone()];
        let report = audit_classpath(&entries, &[]).unwrap();
        assert_eq!(report.readable_entries, 1);
        assert_eq!(report.unreadable_entries, 2);
        assert_eq!(report.resources_indexed, 1);
        let trunc = &report.entry_problems[0];
        assert_eq!(trunc.classpath_index, 1);
        assert_eq!(trunc.problem, EntryProblemKind::Unreadable);
        assert!(trunc.reason.contains("corrupt or truncated"), "{}", trunc.reason);
        assert_eq!(report.entry_problems[1].reason, NOT_AN_ARCHIVE);
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Incomplete);

        // The shuffle-classpath duplicate helper still refuses a corrupt archive.
        assert!(detect_classpath_duplicates(&[good.clone(), truncated]).is_err());
        assert!(detect_classpath_duplicates(&[good, not_jar]).is_ok());
    }

    #[test]
    fn identical_dir_and_jar_duplicates_are_not_conflicts() {
        let dir = tempdir().unwrap();
        let classes = dir.path().join("build/classes/java/main");
        fs::create_dir_all(classes.join("com/acme")).unwrap();
        let cls = api_class(&["a"]);
        fs::write(classes.join("com/acme/Api.class"), &cls).unwrap();
        fs::write(classes.join("app.properties"), b"x=1").unwrap();
        let libs = dir.path().join("build/libs");
        fs::create_dir_all(&libs).unwrap();
        let jar = libs.join("app-1.0.jar");
        fs::write(
            &jar,
            build_stored_jar(&[("com/acme/Api.class", &cls), ("app.properties", b"x=1")]),
        )
        .unwrap();

        let (entries, source) = resolve_project_classpath(dir.path());
        assert_eq!(source.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(source.description.contains("not the resolved runtime classpath"));
        assert_eq!(entries, vec![classes.clone(), jar.clone()]);

        let report = audit_classpath(&entries, &[]).unwrap();
        assert_eq!(report.duplicates.len(), 2);
        assert_eq!(report.identical_duplicates, 2);
        assert_eq!(report.conflicting_duplicates, 0);
        assert_eq!(report.duplicate_pairs.len(), 1);
        let pair = &report.duplicate_pairs[0];
        assert_eq!((pair.winner_index, pair.shadowed_index), (0, 1));
        assert_eq!(pair.duplicates, 2);
        assert_eq!(pair.classes, 1);
        assert_eq!(pair.identical_duplicates, 2);
        assert_eq!(pair.classes_differ + pair.resources_differ + pair.abi_differ, 0);
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Clean);
    }

    #[test]
    fn abi_conflicting_duplicate_is_aggregated_per_pair_and_is_a_conflict() {
        let dir = tempdir().unwrap();
        let old = dir.path().join("api-1.0.jar");
        let new = dir.path().join("api-2.0.jar");
        let same = build_minimal_class("com/acme/Same", "java/lang/Object", &[], &[], &[], false);
        let same_v2 = build_minimal_class("com/acme/Same", "java/lang/Object", &[], &[], &[], true);
        fs::write(
            &old,
            build_stored_jar(&[
                ("com/acme/Api.class", &api_class(&["a"])),
                ("com/acme/Same.class", &same),
                ("com/acme/Ident.class", &same),
            ]),
        )
        .unwrap();
        fs::write(
            &new,
            build_stored_jar(&[
                ("com/acme/Api.class", &api_class(&["a", "b"])),
                ("com/acme/Same.class", &same_v2),
                ("com/acme/Ident.class", &same),
            ]),
        )
        .unwrap();

        let report = audit_classpath(&[old.clone(), new.clone()], &[]).unwrap();
        assert_eq!(report.duplicates.len(), 3);
        assert_eq!(report.conflicting_duplicates, 1);
        assert_eq!(report.identical_duplicates, 1);
        let pair = &report.duplicate_pairs[0];
        assert_eq!(pair.winner_entry, old.to_string_lossy());
        assert_eq!(pair.shadowed_entry, new.to_string_lossy());
        assert_eq!(pair.duplicates, 3);
        assert_eq!(pair.classes_differ, 2);
        assert_eq!(pair.abi_differ, 1);
        assert_eq!(pair.abi_conflict_samples, vec!["com/acme/Api.class"]);
        assert_eq!(pair.differing_samples, vec!["com/acme/Same.class"]);
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Conflict);
        assert_eq!(report.compute_verdict(false).exit_code(), 1);
    }

    #[test]
    fn derives_artifact_coordinates_from_jar_paths() {
        let g = artifact_coordinates(
            "/u/.gradle/caches/modules-2/files-2.1/com.google.guava/guava/30.1.1-jre/87e0/guava-30.1.1-jre.jar",
        )
        .unwrap();
        assert_eq!(g.group.as_deref(), Some("com.google.guava"));
        assert_eq!(g.name, "guava");
        assert_eq!(g.version.as_deref(), Some("30.1.1-jre"));
        assert_eq!(g.origin, "gradle");

        let m = artifact_coordinates("/u/.m2/repository/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar")
            .unwrap();
        assert_eq!(m.group.as_deref(), Some("org.slf4j"));
        assert_eq!(m.name, "slf4j-api");
        assert_eq!(m.version.as_deref(), Some("2.0.9"));

        let f = artifact_coordinates("lib/commons-lang3-3.12.0.jar").unwrap();
        assert_eq!((f.group, f.name.as_str()), (None, "commons-lang3"));
        assert_eq!(f.version.as_deref(), Some("3.12.0"));
        assert_eq!(artifact_coordinates("lib/app.jar").unwrap().version, None);
        assert!(artifact_coordinates("build/classes/java/main").is_none());
    }

    #[test]
    fn uses_current_cached_gradle_probe_and_ignores_stale_one() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();
        fs::write(root.join("build.gradle"), "plugins { id 'java' }").unwrap();
        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "test_classes_dirs": [],
            "classpath": [root.join("build/classes/java/test"), dep],
            "working_dir": null, "jvm_args": [], "system_properties": {}, "environment": {},
            "java_executable": null, "task_path": ":test", "project_dir": root,
        }]);
        let cached = cache.join("k.json");
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        // Make the build file older than the cache entry before persisting its inventory.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(root.join("build.gradle"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::write(&cached, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &cached, &probe_bytes, &[&root]).unwrap();

        let (entries, source) = resolve_project_classpath(&root);
        assert_eq!(source.kind, ClasspathSourceKind::CachedGradleProbe);
        assert_eq!(source.task_path.as_deref(), Some(":test"));
        assert_eq!(source.cache_file.as_deref(), Some(cached.to_string_lossy().as_ref()));
        assert_eq!(entries, vec![root.join("build/classes/java/test"), dep.clone()]);

        // Editing a build file after the probe makes the cache stale: fall back, and say so.
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(root.join("build.gradle"))
            .unwrap()
            .set_modified(future)
            .unwrap();
        let (_, stale) = resolve_project_classpath(&root);
        assert_eq!(stale.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(stale.notes.iter().any(|n| n.contains("ignored cached Gradle probe")));
    }

    #[test]
    fn cp01_detects_linkage_breaking_access_flag_conflicts_and_ignores_benign_flags() {
        let dir = tempdir().unwrap();

        let run_pair = |tag: &str,
                        f1: MemberSpec<'_>,
                        m1: MemberSpec<'_>,
                        f2: MemberSpec<'_>,
                        m2: MemberSpec<'_>| {
            let c1 = build_minimal_class("com/acme/Flags", "java/lang/Object", &[], &[f1], &[m1], false);
            let c2 = build_minimal_class("com/acme/Flags", "java/lang/Object", &[], &[f2], &[m2], false);
            let j1 = dir.path().join(format!("{tag}-a.jar"));
            let j2 = dir.path().join(format!("{tag}-b.jar"));
            fs::write(&j1, build_stored_jar(&[("com/acme/Flags.class", &c1)])).unwrap();
            fs::write(&j2, build_stored_jar(&[("com/acme/Flags.class", &c2)])).unwrap();
            audit_classpath(&[j1, j2], &[]).unwrap()
        };

        // 1. Static vs instance method conflict -> Conflict (not Clean).
        let static_vs_inst_method = run_pair(
            "static-m",
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0001, name: "call", descriptor: "()V" },
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0009, name: "call", descriptor: "()V" }, // ACC_STATIC
        );
        assert_eq!(static_vs_inst_method.conflicting_duplicates, 1);
        assert_eq!(
            static_vs_inst_method.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );
        let m_diff = &static_vs_inst_method.duplicates[0]
            .abi_diff
            .as_ref()
            .unwrap()
            .diffs[0];
        assert!(m_diff.missing_methods[0].contains("call()V"));
        assert!(m_diff.missing_methods[0].contains("static"));
        assert!(m_diff.extra_methods[0].contains("instance"));

        // 2. Static vs instance field conflict -> Conflict.
        let static_vs_inst_field = run_pair(
            "static-f",
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0001, name: "call", descriptor: "()V" },
            MemberSpec { access_flags: 0x0009, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0001, name: "call", descriptor: "()V" },
        );
        assert_eq!(static_vs_inst_field.conflicting_duplicates, 1);
        assert_eq!(
            static_vs_inst_field.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );

        // 3. Visibility downgrade (public vs private / protected vs package-private) -> Conflict.
        let vis_conflict = run_pair(
            "vis",
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0001, name: "call", descriptor: "()V" },
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0002, name: "call", descriptor: "()V" }, // ACC_PRIVATE
        );
        assert_eq!(vis_conflict.conflicting_duplicates, 1);
        assert_eq!(vis_conflict.compute_verdict(false), ClasspathAuditVerdict::Conflict);

        // 4. ACC_ABSTRACT vs concrete method and non-private ACC_FINAL field -> Conflict.
        let abstract_conflict = run_pair(
            "abs",
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0001, name: "call", descriptor: "()V" },
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0401, name: "call", descriptor: "()V" }, // ACC_ABSTRACT
        );
        assert_eq!(abstract_conflict.conflicting_duplicates, 1);
        assert_eq!(
            abstract_conflict.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );

        let final_conflict = run_pair(
            "final",
            MemberSpec { access_flags: 0x0001, name: "f", descriptor: "I" },
            MemberSpec { access_flags: 0x0001, name: "call", descriptor: "()V" },
            MemberSpec { access_flags: 0x0011, name: "f", descriptor: "I" }, // ACC_PUBLIC | ACC_FINAL
            MemberSpec { access_flags: 0x0011, name: "call", descriptor: "()V" },
        );
        assert_eq!(final_conflict.conflicting_duplicates, 1);
        assert_eq!(final_conflict.compute_verdict(false), ClasspathAuditVerdict::Conflict);

        // 5. Benign non-linkage flags (synchronized/native on method, volatile/transient on field,
        //    and final on private/static members) -> Clean.
        let benign = run_pair(
            "benign",
            MemberSpec { access_flags: 0x0002, name: "f", descriptor: "I" }, // private
            MemberSpec { access_flags: 0x0009, name: "call", descriptor: "()V" }, // public static
            MemberSpec { access_flags: 0x00D2, name: "f", descriptor: "I" }, // private | final | volatile | transient
            MemberSpec { access_flags: 0x0139, name: "call", descriptor: "()V" }, // public static final synchronized native
        );
        assert_eq!(benign.conflicting_duplicates, 0);
        assert_eq!(benign.compute_verdict(false), ClasspathAuditVerdict::Clean);
    }

    #[test]
    fn audit01_detects_class_level_linkage_flag_conflicts_with_identical_members() {
        let dir = tempdir().unwrap();

        let run_pair = |tag: &str, win_flags: u16, shadowed_flags: u16| {
            let member_f = MemberSpec {
                access_flags: 0x0001,
                name: "f",
                descriptor: "I",
            };
            let member_m = MemberSpec {
                access_flags: 0x0001,
                name: "call",
                descriptor: "()V",
            };
            let c1 = build_minimal_class_with_flags(
                win_flags,
                "com/acme/ClassFlags",
                "java/lang/Object",
                &[],
                &[member_f],
                &[member_m],
                false,
            );
            let c2 = build_minimal_class_with_flags(
                shadowed_flags,
                "com/acme/ClassFlags",
                "java/lang/Object",
                &[],
                &[member_f],
                &[member_m],
                false,
            );
            let j1 = dir.path().join(format!("{tag}-a.jar"));
            let j2 = dir.path().join(format!("{tag}-b.jar"));
            fs::write(&j1, build_stored_jar(&[("com/acme/ClassFlags.class", &c1)])).unwrap();
            fs::write(&j2, build_stored_jar(&[("com/acme/ClassFlags.class", &c2)])).unwrap();
            audit_classpath(&[j1, j2], &[]).unwrap()
        };

        // 1. Package-private vs public class with identical members -> Conflict.
        let vis = run_pair("cls-vis", 0x0020, 0x0021); // package-private ACC_SUPER vs ACC_PUBLIC | ACC_SUPER
        assert_eq!(vis.conflicting_duplicates, 1);
        assert_eq!(vis.duplicate_pairs[0].abi_differ, 1);
        assert_eq!(vis.compute_verdict(false), ClasspathAuditVerdict::Conflict);
        let diff = &vis.duplicates[0].abi_diff.as_ref().unwrap().diffs[0];
        assert_eq!(
            diff.class_flags_diff.as_deref(),
            Some("winner [package-private class] vs shadowed [public class]")
        );

        // 2. Final, abstract, and interface flag mismatches -> Conflict.
        for (tag, f1, f2) in [
            ("cls-final", 0x0031, 0x0021),     // final vs non-final
            ("cls-abstract", 0x0421, 0x0021),  // abstract vs concrete
            ("cls-iface", 0x0601, 0x0421),     // interface+abstract vs abstract class
        ] {
            let rep = run_pair(tag, f1, f2);
            assert_eq!(rep.conflicting_duplicates, 1, "expected conflict for {tag}");
            assert_eq!(rep.compute_verdict(false), ClasspathAuditVerdict::Conflict);
            assert!(
                rep.duplicates[0]
                    .abi_diff
                    .as_ref()
                    .unwrap()
                    .diffs[0]
                    .class_flags_diff
                    .is_some(),
                "expected class_flags_diff for {tag}"
            );
        }

        // 3. Benign non-linkage class flags (ACC_SUPER / ACC_SYNTHETIC) -> Clean.
        let benign = run_pair("cls-benign", 0x0021, 0x1001); // ACC_PUBLIC | ACC_SUPER vs ACC_PUBLIC | ACC_SYNTHETIC
        assert_eq!(benign.conflicting_duplicates, 0);
        assert!(benign.duplicates[0].abi_diff.is_none());
        assert_eq!(benign.compute_verdict(false), ClasspathAuditVerdict::Clean);
    }

    #[test]
    fn i_stat_18_validates_jvm_descriptor_grammar_before_java_conversion() {
        for (query, expected_desc) in [
            ("P#m(I)I", "(I)I"),
            ("P#m(II)V", "(II)V"),
            ("P#m([I)J", "([I)J"),
            ("P#m(ZBCDFIJS)V", "(ZBCDFIJS)V"),
            ("P#m([[Ljava/lang/String;I)Z", "([[Ljava/lang/String;I)Z"),
            ("P#m(I)", "(I)"),
            ("P#m([I)", "([I)"),
            ("P#m()", "()"),
            // Java-style descriptors still convert cleanly:
            ("P#m(int)", "(I)"),
            ("P#m(int, long[])boolean", "(I[J)Z"),
            ("P#m(java.lang.String, int)void", "(Ljava/lang/String;I)V"),
            ("P#m(Foo)Bar", "(LFoo;)LBar;"),
        ] {
            let parsed = parse_linkage_error(query).unwrap_or_else(|| panic!("parse {query}"));
            assert_eq!(
                parsed.member_descriptor.as_deref(),
                Some(expected_desc),
                "query={query}"
            );
        }

        let dir = tempdir().unwrap();
        let cls = build_minimal_class(
            "com/acme/P",
            "java/lang/Object",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "m",
                    descriptor: "(I)I",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "m",
                    descriptor: "(II)V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "m",
                    descriptor: "([I)J",
                },
            ],
            false,
        );
        let jar = dir.path().join("p.jar");
        fs::write(&jar, build_stored_jar(&[("com/acme/P.class", &cls)])).unwrap();

        let report = audit_classpath(
            &[jar],
            &[
                "com.acme.P#m(I)I".to_string(),
                "com.acme.P#m(II)V".to_string(),
                "com.acme.P#m([I)J".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Clean);
        for res in &report.resolutions {
            assert_eq!(res.winner_has_member, Some(true), "{res:?}");
        }
    }

    #[test]
    fn i_stat_19_walks_superclasses_and_superinterfaces_and_returns_unknown_when_uninspectable() {
        let dir = tempdir().unwrap();

        let iface = build_minimal_class_with_flags(
            0x0601, // ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT
            "com/acme/Iface",
            "java/lang/Object",
            &[],
            &[MemberSpec {
                access_flags: 0x0019,
                name: "IFACE_CONST",
                descriptor: "I",
            }],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "ifaceDefault",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0009, // ACC_STATIC on interface: NOT inherited!
                    name: "ifaceStatic",
                    descriptor: "()V",
                },
            ],
            false,
        );
        let parent_v1 = build_minimal_class(
            "com/acme/Parent",
            "java/lang/Object",
            &["com/acme/Iface"],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "PARENT_FIELD",
                descriptor: "Ljava/lang/String;",
            }],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "<init>",
                    descriptor: "(I)V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "parentMethod",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0002, // ACC_PRIVATE: NOT inherited!
                    name: "parentPrivate",
                    descriptor: "()V",
                },
            ],
            false,
        );
        let parent_v2 = build_minimal_class(
            "com/acme/Parent",
            "java/lang/Object",
            &["com/acme/Iface"],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "PARENT_FIELD",
                descriptor: "Ljava/lang/String;",
            }],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "parentMethod",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "newApi",
                    descriptor: "()V",
                },
            ],
            false,
        );
        let child = build_minimal_class(
            "com/acme/Child",
            "com/acme/Parent",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "childOnly",
                descriptor: "()V",
            }],
            false,
        );

        let child_jar = dir.path().join("child.jar");
        let parent_jar = dir.path().join("parent.jar");
        let iface_jar = dir.path().join("iface.jar");
        fs::write(&child_jar, build_stored_jar(&[("com/acme/Child.class", &child)])).unwrap();
        fs::write(&parent_jar, build_stored_jar(&[("com/acme/Parent.class", &parent_v1)])).unwrap();
        fs::write(&iface_jar, build_stored_jar(&[("com/acme/Iface.class", &iface)])).unwrap();

        let report = audit_classpath(
            &[child_jar.clone(), parent_jar.clone(), iface_jar.clone()],
            &[
                "com.acme.Child#parentMethod()V".to_string(),
                "java.lang.NoSuchFieldError: com.acme.Child.PARENT_FIELD".to_string(),
                "com.acme.Child#ifaceDefault()V".to_string(),
                "java.lang.NoSuchFieldError: com.acme.Child.IFACE_CONST".to_string(),
                "com.acme.Child#toString()Ljava/lang/String;".to_string(),
                "com.acme.Child#ifaceStatic()V".to_string(),
                "com.acme.Iface#ifaceStatic()V".to_string(),
                "com.acme.Child#parentPrivate()V".to_string(),
                "com.acme.Child#<init>(I)V".to_string(),
            ],
        )
        .unwrap();

        assert_eq!(report.resolutions[0].winner_has_member, Some(true)); // parentMethod
        assert_eq!(report.resolutions[1].winner_has_member, Some(true)); // PARENT_FIELD
        assert_eq!(report.resolutions[2].winner_has_member, Some(true)); // ifaceDefault
        assert_eq!(report.resolutions[3].winner_has_member, Some(true)); // IFACE_CONST
        assert_eq!(report.resolutions[4].winner_has_member, Some(true)); // java/lang/Object.toString
        assert_eq!(report.resolutions[5].winner_has_member, Some(false)); // interface static not inherited
        assert_eq!(report.resolutions[6].winner_has_member, Some(true)); // direct on interface
        assert_eq!(report.resolutions[7].winner_has_member, Some(false)); // private not inherited
        assert_eq!(report.resolutions[8].winner_has_member, Some(false)); // <init> not inherited

        // Ordered classpath index: shadowed parent_v2 has newApi, winner parent_v1 lacks it -> Some(false).
        let parent_v2_jar = dir.path().join("parent-v2.jar");
        fs::write(&parent_v2_jar, build_stored_jar(&[("com/acme/Parent.class", &parent_v2)])).unwrap();
        let shadowed_report = audit_classpath(
            &[child_jar.clone(), parent_jar, parent_v2_jar, iface_jar],
            &["java.lang.NoSuchMethodError: com.acme.Child.newApi()V".to_string()],
        )
        .unwrap();
        assert_eq!(shadowed_report.resolutions[0].winner_has_member, Some(false));
        assert_eq!(
            shadowed_report.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );

        // Missing or corrupt or cyclic required ancestor -> winner_has_member is None (unknown), NOT Conflict!
        let orphan = build_minimal_class(
            "com/acme/Orphan",
            "com/acme/MissingParent",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "own",
                descriptor: "()V",
            }],
            false,
        );
        let child_of_corrupt = build_minimal_class(
            "com/acme/ChildOfCorrupt",
            "com/acme/CorruptParent",
            &[],
            &[],
            &[],
            false,
        );
        let cyc_a = build_minimal_class("com/acme/CycA", "com/acme/CycB", &[], &[], &[], false);
        let cyc_b = build_minimal_class("com/acme/CycB", "com/acme/CycA", &[], &[], &[], false);

        let partial_jar = dir.path().join("partial.jar");
        fs::write(
            &partial_jar,
            build_stored_jar(&[
                ("com/acme/Orphan.class", &orphan),
                ("com/acme/ChildOfCorrupt.class", &child_of_corrupt),
                ("com/acme/CorruptParent.class", b"not-valid-class-bytes"),
                ("com/acme/CycA.class", &cyc_a),
                ("com/acme/CycB.class", &cyc_b),
            ]),
        )
        .unwrap();

        let unknown_rep = audit_classpath(
            &[partial_jar],
            &[
                "com.acme.Orphan#maybeInherited()V".to_string(),
                "com.acme.Orphan#own()V".to_string(),
                "com.acme.ChildOfCorrupt#maybeInherited()V".to_string(),
                "com.acme.CycA#maybeInherited()V".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(unknown_rep.resolutions[0].winner_has_member, None);
        assert!(unknown_rep.resolutions[0].diagnosis.contains("UNKNOWN"));
        assert!(unknown_rep.resolutions[0]
            .diagnosis
            .contains("com/acme/MissingParent"));
        assert_eq!(unknown_rep.resolutions[1].winner_has_member, Some(true));
        assert_eq!(unknown_rep.resolutions[2].winner_has_member, None);
        assert_eq!(unknown_rep.resolutions[3].winner_has_member, None);
        assert_eq!(unknown_rep.compute_verdict(false), ClasspathAuditVerdict::Clean);
    }

    #[test]
    fn i_stat_20_selects_multi_release_jar_classes_separately_from_raw_resources() {
        let dir = tempdir().unwrap();

        let foo_v8 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "baseOnly",
                descriptor: "()V",
            }],
            false,
        );
        let foo_v17 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "baseOnly",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "v17Method",
                    descriptor: "()V",
                },
            ],
            false,
        );
        let foo_v21 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "baseOnly",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "v21Method",
                    descriptor: "()V",
                },
            ],
            false,
        );
        let only_17 = build_minimal_class(
            "com/acme/Only17",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "ping",
                descriptor: "()V",
            }],
            false,
        );

        let mr_jar = dir.path().join("mr.jar");
        fs::write(
            &mr_jar,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n"),
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_v17),
                ("META-INF/versions/21/com/acme/Foo.class", &foo_v21),
                ("META-INF/versions/17/com/acme/Only17.class", &only_17),
                ("META-INF/versions/17/mr-resource.txt", b"v17-res\n"),
                ("shared.properties", b"mode=mr\n"),
            ]),
        )
        .unwrap();

        // 1. Default release (Java 25): selects v21 Foo and v17 Only17; zero self-duplicates.
        let default_rep = audit_classpath(
            &[mr_jar.clone()],
            &[
                "com.acme.Foo#v21Method()V".to_string(),
                "com.acme.Foo#v17Method()V".to_string(),
                "com.acme.Only17#ping()V".to_string(),
            ],
        )
        .unwrap();
        assert!(default_rep.duplicates.is_empty());
        assert_eq!(default_rep.resolutions[0].winner_has_member, Some(true));
        assert_eq!(default_rep.resolutions[1].winner_has_member, Some(false));
        assert_eq!(default_rep.resolutions[2].winner_has_member, Some(true));

        // 2. Target release 17: selects v17 Foo (has v17Method, lacks v21Method).
        let rep_17 = audit_classpath_with_release(
            &[mr_jar.clone()],
            &[
                "com.acme.Foo#v17Method()V".to_string(),
                "com.acme.Foo#v21Method()V".to_string(),
            ],
            false,
            Some(17),
        )
        .unwrap();
        assert_eq!(rep_17.resolutions[0].winner_has_member, Some(true));
        assert_eq!(rep_17.resolutions[1].winner_has_member, Some(false));

        // 3. Target release 8: selects base v8 Foo and omits Only17.
        let rep_8 = audit_classpath_with_release(
            &[mr_jar.clone()],
            &[
                "com.acme.Foo#baseOnly()V".to_string(),
                "com.acme.Foo#v17Method()V".to_string(),
                "com.acme.Only17#ping()V".to_string(),
            ],
            false,
            Some(8),
        )
        .unwrap();
        assert_eq!(rep_8.resolutions[0].winner_has_member, Some(true));
        assert_eq!(rep_8.resolutions[1].winner_has_member, Some(false));
        assert!(!rep_8.resolutions[2].class_found);

        // 4. Without `Multi-Release: true` in manifest, META-INF/versions/* classes are ignored.
        let non_mr_jar = dir.path().join("non-mr.jar");
        fs::write(
            &non_mr_jar,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\n"),
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_v17),
            ]),
        )
        .unwrap();
        let non_mr_rep = audit_classpath(
            &[non_mr_jar],
            &["com.acme.Foo#v17Method()V".to_string()],
        )
        .unwrap();
        assert_eq!(non_mr_rep.resolutions[0].winner_has_member, Some(false));

        // 5. Duplicate comparison against a plain JAR compares MR-selected classes AND
        //    MR-selected ordinary resources (with plain JAR's non-MR META-INF/versions/* remaining raw metadata).
        let plain_jar = dir.path().join("plain.jar");
        fs::write(
            &plain_jar,
            build_stored_jar(&[
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/17/mr-resource.txt", b"v17-plain\n"),
                ("mr-resource.txt", b"plain-res\n"),
                ("shared.properties", b"mode=plain\n"),
            ]),
        )
        .unwrap();
        let dup_rep = audit_classpath(&[mr_jar.clone(), plain_jar.clone()], &[]).unwrap();
        let dup_paths: Vec<&str> = dup_rep
            .duplicates
            .iter()
            .map(|d| d.resource_path.as_str())
            .collect();
        assert_eq!(
            dup_paths,
            vec!["com/acme/Foo.class", "mr-resource.txt", "shared.properties"]
        );
        let abi = dup_rep.duplicates[0].abi_diff.as_ref().unwrap();
        assert_eq!(abi.diffs[0].extra_methods, vec!["v21Method()V"]);

        let dup_with_meta =
            detect_classpath_duplicates_with_options(&[mr_jar, plain_jar], true).unwrap();
        let meta_paths: Vec<&str> = dup_with_meta
            .iter()
            .map(|d| d.resource_path.as_str())
            .collect();
        assert!(
            !meta_paths.contains(&"META-INF/versions/17/mr-resource.txt"),
            "MR JAR resolves META-INF/versions/17/mr-resource.txt as logical mr-resource.txt: {meta_paths:?}"
        );
        assert!(meta_paths.contains(&"mr-resource.txt"), "{meta_paths:?}");
        assert!(meta_paths.contains(&"com/acme/Foo.class"), "{meta_paths:?}");
        assert!(meta_paths.contains(&"shared.properties"), "{meta_paths:?}");
    }

    #[test]
    fn j_stat_03_parses_field_descriptor_and_enforces_descriptor_equality() {
        let q_int = parse_linkage_error(
            "java.lang.NoSuchFieldError: Class com.acme.Sample does not have member field 'int value'",
        )
        .unwrap();
        assert_eq!(q_int.kind, LinkageErrorKind::NoSuchFieldError);
        assert_eq!(q_int.class_name, "com.acme.Sample");
        assert_eq!(q_int.member_name.as_deref(), Some("value"));
        assert_eq!(q_int.member_descriptor.as_deref(), Some("I"));

        let q_arr = parse_linkage_error(
            "java.lang.NoSuchFieldError: Class com.acme.Sample does not have member field 'java.lang.String[] items'",
        )
        .unwrap();
        assert_eq!(q_arr.member_name.as_deref(), Some("items"));
        assert_eq!(
            q_arr.member_descriptor.as_deref(),
            Some("[Ljava/lang/String;")
        );

        let q_untyped = parse_linkage_error(
            "java.lang.NoSuchFieldError: Class com.acme.Sample does not have member field 'value'",
        )
        .unwrap();
        assert_eq!(q_untyped.member_name.as_deref(), Some("value"));
        assert_eq!(q_untyped.member_descriptor, None);

        let q_lookup = parse_linkage_error("com.acme.Sample#value:J").unwrap();
        assert_eq!(q_lookup.kind, LinkageErrorKind::MemberLookup);
        assert_eq!(q_lookup.member_name.as_deref(), Some("value"));
        assert_eq!(q_lookup.member_descriptor.as_deref(), Some("J"));

        let dir = tempdir().unwrap();
        let sample_v1 = build_minimal_class(
            "com/acme/Sample",
            "java/lang/Object",
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "value",
                descriptor: "I",
            }],
            &[],
            false,
        );
        let sample_v2 = build_minimal_class(
            "com/acme/Sample",
            "java/lang/Object",
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "value",
                descriptor: "J",
            }],
            &[],
            false,
        );
        let jar_v1 = dir.path().join("sample-v1.jar");
        let jar_v2 = dir.path().join("sample-v2.jar");
        fs::write(
            &jar_v1,
            build_stored_jar(&[("com/acme/Sample.class", &sample_v1)]),
        )
        .unwrap();
        fs::write(
            &jar_v2,
            build_stored_jar(&[("com/acme/Sample.class", &sample_v2)]),
        )
        .unwrap();

        let report = audit_classpath(
            &[jar_v1.clone(), jar_v2.clone()],
            &[
                "java.lang.NoSuchFieldError: Class com.acme.Sample does not have member field 'long value'".to_string(),
                "java.lang.NoSuchFieldError: Class com.acme.Sample does not have member field 'int value'".to_string(),
                "java.lang.NoSuchFieldError: com.acme.Sample.value".to_string(),
                "com.acme.Sample#value:J".to_string(),
            ],
        )
        .unwrap();

        // Querying 'long value' must NOT match 'int value' in winner jar_v1!
        let r_long = &report.resolutions[0];
        assert_eq!(r_long.winner_has_member, Some(false));
        assert_eq!(r_long.entries_with_member, vec![jar_v2.to_string_lossy()]);
        assert_eq!(r_long.entries_without_member, vec![jar_v1.to_string_lossy()]);
        assert!(r_long.diagnosis.contains("Shadowing conflict"));
        assert!(r_long.diagnosis.contains("value:J"));

        // Querying 'int value' matches only jar_v1.
        let r_int = &report.resolutions[1];
        assert_eq!(r_int.winner_has_member, Some(true));
        assert_eq!(r_int.entries_with_member, vec![jar_v1.to_string_lossy()]);
        assert_eq!(r_int.entries_without_member, vec![jar_v2.to_string_lossy()]);

        // Untyped query matches both.
        let r_untyped = &report.resolutions[2];
        assert_eq!(r_untyped.winner_has_member, Some(true));
        assert_eq!(r_untyped.entries_with_member.len(), 2);

        // Typed MemberLookup com.acme.Sample#value:J also enforces descriptor equality.
        let r_lookup_long = &report.resolutions[3];
        assert_eq!(r_lookup_long.winner_has_member, Some(false));
        assert_eq!(r_lookup_long.entries_with_member, vec![jar_v2.to_string_lossy()]);
        assert_eq!(report.compute_verdict(false), ClasspathAuditVerdict::Conflict);
    }

    #[test]
    fn j_stat_12_cr_only_manifest_line_endings_handle_multi_release_and_section_boundaries() {
        let dir = tempdir().unwrap();
        let foo_v8 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "baseOnly",
                descriptor: "()V",
            }],
            false,
        );
        let foo_v17 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "baseOnly",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "v17Method",
                    descriptor: "()V",
                },
            ],
            false,
        );

        // 1. CR-only `\r` line endings enable Multi-Release: true.
        let cr_jar = dir.path().join("mr-cr.jar");
        fs::write(
            &cr_jar,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\rMulti-Release: true\r"),
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_v17),
            ]),
        )
        .unwrap();
        let cr_rep = audit_classpath(&[cr_jar], &["com.acme.Foo#v17Method()V".to_string()]).unwrap();
        assert_eq!(cr_rep.resolutions[0].winner_has_member, Some(true));

        // 2. CR-only continuation unfolding (`\r  true\r`) enables Multi-Release: true.
        let cr_fold_jar = dir.path().join("mr-cr-fold.jar");
        fs::write(
            &cr_fold_jar,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\rMulti-Release:\r  true\r"),
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_v17),
            ]),
        )
        .unwrap();
        let cr_fold_rep =
            audit_classpath(&[cr_fold_jar], &["com.acme.Foo#v17Method()V".to_string()]).unwrap();
        assert_eq!(cr_fold_rep.resolutions[0].winner_has_member, Some(true));

        // 3. Consecutive CR (`\r\r`) terminates the main section, so per-entry Multi-Release is ignored.
        let cr_sec_jar = dir.path().join("mr-cr-section.jar");
        fs::write(
            &cr_sec_jar,
            build_stored_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\rCreated-By: test\r\rName: com/acme/Foo.class\rMulti-Release: true\r",
                ),
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_v17),
            ]),
        )
        .unwrap();
        let cr_sec_rep =
            audit_classpath(&[cr_sec_jar], &["com.acme.Foo#v17Method()V".to_string()]).unwrap();
        assert_eq!(cr_sec_rep.resolutions[0].winner_has_member, Some(false));
    }

    #[test]
    fn l_stat_06_requires_canonical_decimal_version_for_multi_release_entries() {
        assert_eq!(
            classify_jar_class_entry("META-INF/versions/9/com/acme/Foo.class"),
            Some((9, "com/acme/Foo.class".to_string()))
        );
        assert_eq!(
            classify_jar_class_entry("META-INF/versions/21/com/acme/Foo.class"),
            Some((21, "com/acme/Foo.class".to_string()))
        );
        for bad in [
            "META-INF/versions/09/com/acme/Foo.class",
            "META-INF/versions/+9/com/acme/Foo.class",
            "META-INF/versions/-9/com/acme/Foo.class",
            "META-INF/versions/009/com/acme/Foo.class",
            "META-INF/versions/0/com/acme/Foo.class",
            "META-INF/versions/8/com/acme/Foo.class",
            "META-INF/versions/08/com/acme/Foo.class",
            "META-INF/versions/+17/com/acme/Foo.class",
            "META-INF/versions/ 9/com/acme/Foo.class",
            "META-INF/versions/9 /com/acme/Foo.class",
            "META-INF/versions//com/acme/Foo.class",
        ] {
            assert_eq!(
                classify_jar_class_entry(bad),
                None,
                "non-canonical version entry '{bad}' must be rejected"
            );
        }

        let dir = tempdir().unwrap();
        let foo_v8 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "baseOnly",
                descriptor: "()V",
            }],
            false,
        );
        let foo_bad = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "badVersionMethod",
                descriptor: "()V",
            }],
            false,
        );
        let only_bad = build_minimal_class(
            "com/acme/OnlyBad",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "ping",
                descriptor: "()V",
            }],
            false,
        );
        let foo_v9 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "baseOnly",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "v9Method",
                    descriptor: "()V",
                },
            ],
            false,
        );

        let mr_jar = dir.path().join("mr-noncanon.jar");
        fs::write(
            &mr_jar,
            build_stored_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
                ),
                ("com/acme/Foo.class", &foo_v8),
                ("META-INF/versions/09/com/acme/Foo.class", &foo_bad),
                ("META-INF/versions/+9/com/acme/Foo.class", &foo_bad),
                ("META-INF/versions/09/com/acme/OnlyBad.class", &only_bad),
                ("META-INF/versions/+9/com/acme/OnlyBad.class", &only_bad),
                ("META-INF/versions/9/com/acme/Foo.class", &foo_v9),
            ]),
        )
        .unwrap();

        let rep = audit_classpath_with_release(
            &[mr_jar],
            &[
                "com.acme.Foo#v9Method()V".to_string(),
                "com.acme.Foo#badVersionMethod()V".to_string(),
                "com.acme.OnlyBad#ping()V".to_string(),
            ],
            false,
            Some(17),
        )
        .unwrap();
        assert_eq!(rep.resolutions[0].winner_has_member, Some(true));
        assert_eq!(rep.resolutions[1].winner_has_member, Some(false));
        assert!(!rep.resolutions[2].class_found);
    }

    #[test]
    fn k_stat_11_parses_unquoted_qualified_java_field_types_and_preserves_single_token() {
        let q_str =
            parse_linkage_error("java.lang.NoSuchFieldError: java.lang.String p.C.name").unwrap();
        assert_eq!(q_str.kind, LinkageErrorKind::NoSuchFieldError);
        assert_eq!(q_str.class_name, "p.C");
        assert_eq!(q_str.member_name.as_deref(), Some("name"));
        assert_eq!(
            q_str.member_descriptor.as_deref(),
            Some("Ljava/lang/String;")
        );

        let q_arr =
            parse_linkage_error("java.lang.NoSuchFieldError: java.lang.String[] p.C.items")
                .unwrap();
        assert_eq!(q_arr.class_name, "p.C");
        assert_eq!(q_arr.member_name.as_deref(), Some("items"));
        assert_eq!(
            q_arr.member_descriptor.as_deref(),
            Some("[Ljava/lang/String;")
        );

        let q_mods = parse_linkage_error(
            "java.lang.NoSuchFieldError: public static final java.lang.String p.C.NAME",
        )
        .unwrap();
        assert_eq!(q_mods.class_name, "p.C");
        assert_eq!(q_mods.member_name.as_deref(), Some("NAME"));
        assert_eq!(
            q_mods.member_descriptor.as_deref(),
            Some("Ljava/lang/String;")
        );

        let q_prim = parse_linkage_error("java.lang.NoSuchFieldError: int p.C.count").unwrap();
        assert_eq!(q_prim.class_name, "p.C");
        assert_eq!(q_prim.member_name.as_deref(), Some("count"));
        assert_eq!(q_prim.member_descriptor.as_deref(), Some("I"));

        let q_single = parse_linkage_error("java.lang.NoSuchFieldError: p.C.name").unwrap();
        assert_eq!(q_single.class_name, "p.C");
        assert_eq!(q_single.member_name.as_deref(), Some("name"));
        assert_eq!(q_single.member_descriptor, None);

        let q_trail_paren =
            parse_linkage_error("java.lang.NoSuchFieldError: p.C.name (at Main.java:12)").unwrap();
        assert_eq!(q_trail_paren.class_name, "p.C");
        assert_eq!(q_trail_paren.member_name.as_deref(), Some("name"));
        assert_eq!(q_trail_paren.member_descriptor, None);

        let q_trail_prose =
            parse_linkage_error("java.lang.NoSuchFieldError: p.C.name from com.acme.Caller")
                .unwrap();
        assert_eq!(q_trail_prose.class_name, "p.C");
        assert_eq!(q_trail_prose.member_name.as_deref(), Some("name"));
        assert_eq!(q_trail_prose.member_descriptor, None);

        // End-to-end resolution distinguishes `int name` from `java.lang.String name`.
        let dir = tempdir().unwrap();
        let c_v1 = build_minimal_class(
            "p/C",
            "java/lang/Object",
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "name",
                descriptor: "I",
            }],
            &[],
            false,
        );
        let c_v2 = build_minimal_class(
            "p/C",
            "java/lang/Object",
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "name",
                descriptor: "Ljava/lang/String;",
            }],
            &[],
            false,
        );
        let jar_v1 = dir.path().join("c-v1.jar");
        let jar_v2 = dir.path().join("c-v2.jar");
        fs::write(&jar_v1, build_stored_jar(&[("p/C.class", &c_v1)])).unwrap();
        fs::write(&jar_v2, build_stored_jar(&[("p/C.class", &c_v2)])).unwrap();

        let report = audit_classpath(
            &[jar_v1.clone(), jar_v2.clone()],
            &["java.lang.NoSuchFieldError: java.lang.String p.C.name".to_string()],
        )
        .unwrap();
        assert_eq!(report.resolutions[0].winner_has_member, Some(false));
        assert_eq!(
            report.resolutions[0].entries_with_member,
            vec![jar_v2.to_string_lossy()]
        );
        assert_eq!(
            report.resolutions[0].entries_without_member,
            vec![jar_v1.to_string_lossy()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn m_stat_10_scans_symlinked_class_files_without_following_dir_symlink_cycles() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let target_dir = dir.path().join("targets");
        let classes_dir = dir.path().join("classes");
        let pkg_dir = classes_dir.join("com/acme");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&pkg_dir).unwrap();

        let foo_old = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "oldMethod",
                descriptor: "()V",
            }],
            false,
        );
        let foo_new = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "newMethod",
                descriptor: "()V",
            }],
            false,
        );

        let real_foo = target_dir.join("FooTarget.class");
        fs::write(&real_foo, &foo_old).unwrap();

        // Symlinked `.class` file inside the classpath directory, plus a dir symlink cycle
        // (`classes/cycle -> classes`) and a broken `.class` symlink.
        symlink(&real_foo, pkg_dir.join("Foo.class")).unwrap();
        symlink(&classes_dir, classes_dir.join("cycle")).unwrap();
        symlink(target_dir.join("does-not-exist.class"), pkg_dir.join("Broken.class")).unwrap();

        // Also place a conflicting version in a second classpath JAR to verify resolution & duplicates.
        let second_jar = dir.path().join("second.jar");
        fs::write(
            &second_jar,
            build_stored_jar(&[("com/acme/Foo.class", &foo_new)]),
        )
        .unwrap();

        let report = audit_classpath(
            &[classes_dir.clone(), second_jar.clone()],
            &["com.acme.Foo#newMethod()V".to_string()],
        )
        .unwrap();
        assert!(report.entry_problems.is_empty(), "{:?}", report.entry_problems);
        assert_eq!(report.resolutions.len(), 1);
        assert!(report.resolutions[0].class_found);
        assert_eq!(report.resolutions[0].winner_has_member, Some(false));
        assert_eq!(
            report.resolutions[0].entries_with_member,
            vec![second_jar.to_string_lossy()]
        );
        assert_eq!(
            report.resolutions[0].entries_without_member,
            vec![classes_dir.to_string_lossy()]
        );
        assert_eq!(report.duplicates.len(), 1);
        assert_eq!(report.duplicates[0].resource_path, "com/acme/Foo.class");

        // Passing a symlinked directory itself as a classpath entry also finds symlinked `.class` files.
        let linked_cp_dir = dir.path().join("linked-classes");
        symlink(&classes_dir, &linked_cp_dir).unwrap();
        let linked_report = audit_classpath(
            &[linked_cp_dir],
            &["com.acme.Foo#oldMethod()V".to_string()],
        )
        .unwrap();
        assert!(linked_report.entry_problems.is_empty(), "{:?}", linked_report.entry_problems);
        assert_eq!(linked_report.resolutions[0].winner_has_member, Some(true));
    }

    #[test]
    fn o_stat_02_detects_super_class_and_interface_abi_conflicts() {
        let dir = tempdir().unwrap();
        let member_f = MemberSpec {
            access_flags: 0x0001,
            name: "f",
            descriptor: "I",
        };
        let member_m = MemberSpec {
            access_flags: 0x0001,
            name: "call",
            descriptor: "()V",
        };

        let run_pair = |tag: &str,
                        win_super: &str,
                        win_ifaces: &[&str],
                        shadow_super: &str,
                        shadow_ifaces: &[&str]| {
            let c1 = build_minimal_class(
                "com/acme/Hierarchy",
                win_super,
                win_ifaces,
                &[member_f],
                &[member_m],
                false,
            );
            let c2 = build_minimal_class(
                "com/acme/Hierarchy",
                shadow_super,
                shadow_ifaces,
                &[member_f],
                &[member_m],
                false,
            );
            let j1 = dir.path().join(format!("{tag}-a.jar"));
            let j2 = dir.path().join(format!("{tag}-b.jar"));
            fs::write(&j1, build_stored_jar(&[("com/acme/Hierarchy.class", &c1)])).unwrap();
            fs::write(&j2, build_stored_jar(&[("com/acme/Hierarchy.class", &c2)])).unwrap();
            audit_classpath(&[j1, j2], &[]).unwrap()
        };

        // 1. Differing super_class with identical flags and members -> Conflict.
        let super_rep = run_pair(
            "super",
            "com/acme/BaseA",
            &["com/acme/Marker"],
            "com/acme/BaseB",
            &["com/acme/Marker"],
        );
        assert_eq!(super_rep.conflicting_duplicates, 1);
        assert_eq!(super_rep.duplicate_pairs[0].abi_differ, 1);
        assert_eq!(
            super_rep.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );
        let super_diff = &super_rep.duplicates[0].abi_diff.as_ref().unwrap().diffs[0];
        assert_eq!(
            super_diff.super_class_diff.as_deref(),
            Some("winner [com/acme/BaseA] vs shadowed [com/acme/BaseB]")
        );
        assert!(super_diff.missing_interfaces.is_empty());
        assert!(super_diff.extra_interfaces.is_empty());

        // 2. Differing direct interfaces with identical super_class, flags, and members -> Conflict.
        let iface_rep = run_pair(
            "ifaces",
            "java/lang/Object",
            &["com/acme/IfaceA", "com/acme/IfaceC"],
            "java/lang/Object",
            &["com/acme/IfaceA", "com/acme/IfaceB"],
        );
        assert_eq!(iface_rep.conflicting_duplicates, 1);
        assert_eq!(iface_rep.duplicate_pairs[0].abi_differ, 1);
        assert_eq!(
            iface_rep.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );
        let iface_diff = &iface_rep.duplicates[0].abi_diff.as_ref().unwrap().diffs[0];
        assert!(iface_diff.super_class_diff.is_none());
        assert_eq!(iface_diff.missing_interfaces, vec!["com/acme/IfaceB"]);
        assert_eq!(iface_diff.extra_interfaces, vec!["com/acme/IfaceC"]);

        // 3. Reordered direct interfaces (same set) with identical super_class/flags/members -> Clean.
        let reordered = run_pair(
            "reordered",
            "java/lang/Object",
            &["com/acme/IfaceA", "com/acme/IfaceB"],
            "java/lang/Object",
            &["com/acme/IfaceB", "com/acme/IfaceA"],
        );
        assert_eq!(reordered.conflicting_duplicates, 0);
        assert!(reordered.duplicates[0].abi_diff.is_none());
        assert_eq!(reordered.compute_verdict(false), ClasspathAuditVerdict::Clean);
    }

    #[cfg(unix)]
    #[test]
    fn u_stat_02_symlinked_package_directory_wins_classpath_and_cycles_mark_incomplete() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let classes_dir = dir.path().join("classes");
        let external_pkg = dir.path().join("external_acme");
        fs::create_dir_all(classes_dir.join("com")).unwrap();
        fs::create_dir_all(&external_pkg).unwrap();

        let winner_cls = build_minimal_class(
            "com/acme/Api",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "oldMethod",
                descriptor: "()V",
            }],
            false,
        );
        let shadowed_cls = build_minimal_class(
            "com/acme/Api",
            "java/lang/Object",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001,
                    name: "oldMethod",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0001,
                    name: "newMethod",
                    descriptor: "()V",
                },
            ],
            false,
        );
        fs::write(external_pkg.join("Api.class"), &winner_cls).unwrap();
        symlink(&external_pkg, classes_dir.join("com/acme")).unwrap();

        let second_jar = dir.path().join("second.jar");
        fs::write(
            &second_jar,
            build_stored_jar(&[("com/acme/Api.class", &shadowed_cls)]),
        )
        .unwrap();

        let clean_report = audit_classpath(
            &[classes_dir.clone(), second_jar.clone()],
            &["com.acme.Api#newMethod()V".to_string()],
        )
        .unwrap();
        assert!(!clean_report.incomplete, "{:?}", clean_report.scan_notes);
        assert_eq!(clean_report.conflicting_duplicates, 1);
        assert_eq!(clean_report.duplicates.len(), 1);
        assert_eq!(
            clean_report.duplicates[0].winner.classpath_entry,
            classes_dir.to_string_lossy()
        );
        assert_eq!(clean_report.resolutions[0].winner_has_member, Some(false));
        assert_eq!(
            clean_report.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );

        // Adding a cyclic symlinked package dir marks the audit incomplete and preserves detection.
        symlink(&classes_dir, external_pkg.join("loop")).unwrap();
        let cyclic_report = audit_classpath(
            &[classes_dir.clone(), second_jar],
            &["com.acme.Api#newMethod()V".to_string()],
        )
        .unwrap();
        assert!(cyclic_report.incomplete);
        assert!(
            cyclic_report.scan_notes.iter().any(|n| n.contains("cyclic")),
            "expected cyclic note, got {:?}",
            cyclic_report.scan_notes
        );
        assert_eq!(
            cyclic_report.compute_verdict(false),
            ClasspathAuditVerdict::Incomplete
        );
        assert_eq!(cyclic_report.conflicting_duplicates, 1);
    }

    #[test]
    fn v_stat_06_decode_mutf8_distinguishes_supplementary_code_points_for_abi_conflicts() {
        fn encode_mutf8(s: &str) -> Vec<u8> {
            let mut out = Vec::new();
            for ch in s.chars() {
                let cp = ch as u32;
                if cp == 0 {
                    out.extend_from_slice(&[0xC0, 0x80]);
                } else if cp <= 0x7F {
                    out.push(cp as u8);
                } else if cp <= 0x7FF {
                    out.push(0xC0 | ((cp >> 6) as u8));
                    out.push(0x80 | ((cp & 0x3F) as u8));
                } else if cp <= 0xFFFF {
                    out.push(0xE0 | ((cp >> 12) as u8));
                    out.push(0x80 | (((cp >> 6) & 0x3F) as u8));
                    out.push(0x80 | ((cp & 0x3F) as u8));
                } else {
                    let v = cp - 0x1_0000;
                    let hi = 0xD800 + (v >> 10);
                    let lo = 0xDC00 + (v & 0x3FF);
                    for u in [hi, lo] {
                        out.push(0xE0 | ((u >> 12) as u8));
                        out.push(0x80 | (((u >> 6) & 0x3F) as u8));
                        out.push(0x80 | ((u & 0x3F) as u8));
                    }
                }
            }
            out
        }

        fn build_class_with_raw_method_name(method_name_mutf8: &[u8]) -> Vec<u8> {
            struct RawCp {
                bytes: Vec<u8>,
                next_idx: u16,
            }
            impl RawCp {
                fn push_utf8(&mut self, bytes: &[u8]) -> u16 {
                    let idx = self.next_idx;
                    self.next_idx += 1;
                    self.bytes.push(1u8);
                    self.bytes.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                    self.bytes.extend_from_slice(bytes);
                    idx
                }
                fn push_class(&mut self, name: &[u8]) -> u16 {
                    let name_idx = self.push_utf8(name);
                    let idx = self.next_idx;
                    self.next_idx += 1;
                    self.bytes.push(7u8);
                    self.bytes.extend_from_slice(&name_idx.to_be_bytes());
                    idx
                }
            }
            let mut cp = RawCp {
                bytes: Vec::new(),
                next_idx: 1,
            };

            let this_cp = cp.push_class(b"com/acme/EmojiApi");
            let super_cp = cp.push_class(b"java/lang/Object");
            let m_name_cp = cp.push_utf8(method_name_mutf8);
            let m_desc_cp = cp.push_utf8(b"()V");

            let mut out = Vec::new();
            out.extend_from_slice(&CLASSFILE_MAGIC.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&61u16.to_be_bytes());
            out.extend_from_slice(&cp.next_idx.to_be_bytes());
            out.extend_from_slice(&cp.bytes);
            out.extend_from_slice(&0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SUPER
            out.extend_from_slice(&this_cp.to_be_bytes());
            out.extend_from_slice(&super_cp.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // interfaces_count
            out.extend_from_slice(&0u16.to_be_bytes()); // fields_count
            out.extend_from_slice(&1u16.to_be_bytes()); // methods_count
            out.extend_from_slice(&0x0001u16.to_be_bytes()); // ACC_PUBLIC
            out.extend_from_slice(&m_name_cp.to_be_bytes());
            out.extend_from_slice(&m_desc_cp.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
            out.extend_from_slice(&0u16.to_be_bytes()); // class attributes_count
            out
        }

        // Direct MUTF-8 decoding check (supplementary pairs + embedded NUL).
        let raw_a = encode_mutf8("op\u{1F600}");
        let raw_b = encode_mutf8("op\u{1F601}");
        assert_eq!(raw_a, b"op\xED\xA0\xBD\xED\xB8\x80");
        assert_eq!(raw_b, b"op\xED\xA0\xBD\xED\xB8\x81");
        assert_eq!(decode_mutf8(&raw_a), "op\u{1F600}");
        assert_eq!(decode_mutf8(&raw_b), "op\u{1F601}");
        assert_eq!(decode_mutf8(&encode_mutf8("a\0\u{10FFFF}")), "a\0\u{10FFFF}");

        let dir = tempdir().unwrap();
        let jar_a = dir.path().join("a.jar");
        let jar_b = dir.path().join("b.jar");
        fs::write(
            &jar_a,
            build_stored_jar(&[(
                "com/acme/EmojiApi.class",
                &build_class_with_raw_method_name(&raw_a),
            )]),
        )
        .unwrap();
        fs::write(
            &jar_b,
            build_stored_jar(&[(
                "com/acme/EmojiApi.class",
                &build_class_with_raw_method_name(&raw_b),
            )]),
        )
        .unwrap();

        let report = audit_classpath(&[jar_a, jar_b], &[]).unwrap();
        assert_eq!(
            report.conflicting_duplicates, 1,
            "distinct supplementary code point methods must surface as an ABI conflict: {report:?}"
        );
        assert_eq!(
            report.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );
        let diff = &report.duplicates[0].abi_diff.as_ref().unwrap().diffs[0];
        assert_eq!(diff.missing_methods, vec!["op\u{1F601}()V"]);
        assert_eq!(diff.extra_methods, vec!["op\u{1F600}()V"]);
    }

    #[test]
    fn w_stat_02_buildsrc_and_build_logic_changes_invalidate_cached_gradle_probe() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let sub = root.join("sub-app");
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(sub.join("build/classes/java/main")).unwrap();
        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"w02\"\n").unwrap();
        fs::write(root.join("build.gradle.kts"), "").unwrap();
        fs::write(sub.join("build.gradle.kts"), "").unwrap();

        let build_src_kt = root.join("buildSrc/src/main/kotlin/Conventions.kt");
        let build_src_out = root.join("buildSrc/build/libs/buildSrc.jar");
        let build_logic_kts = root.join("build-logic/conventions/src/main/kotlin/app.gradle.kts");
        let build_logic_out = root.join("build-logic/conventions/build/classes/App.class");
        for p in [&build_src_kt, &build_src_out, &build_logic_kts, &build_logic_out] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "// fixture\n").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.join("buildSrc"),
            root.join("buildSrc/src/main/kotlin/loop"),
        )
        .unwrap();

        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "classpath": [sub.join("build/classes/java/test"), dep],
            "task_path": ":sub-app:test",
            "project_dir": sub,
        }]);
        let cached = cache.join("probe.json");
        let probe_bytes = serde_json::to_vec(&record).unwrap();

        let set_mtime = |path: &Path, t: std::time::SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };

        let now = std::time::SystemTime::now();
        let old = now - std::time::Duration::from_secs(3600);
        let future = now + std::time::Duration::from_secs(3600);

        for p in [
            root.join("settings.gradle.kts"),
            root.join("build.gradle.kts"),
            sub.join("build.gradle.kts"),
            build_src_kt.clone(),
            build_logic_kts.clone(),
        ] {
            set_mtime(&p, old);
        }
        // Build outputs inside `buildSrc/build` and `build-logic/*/build` being newer must NOT invalidate!
        set_mtime(&build_src_out, future);
        set_mtime(&build_logic_out, future);

        fs::write(&cached, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &cached, &probe_bytes, &[&sub]).unwrap();

        let (entries, valid_src) = resolve_project_classpath(&sub);
        assert_eq!(valid_src.kind, ClasspathSourceKind::CachedGradleProbe);
        assert_eq!(entries, vec![sub.join("build/classes/java/test"), dep]);

        // 1. Editing a `buildSrc/` convention plugin source invalidates the cached probe.
        set_mtime(&build_src_kt, future);
        let (_, stale_build_src) = resolve_project_classpath(&sub);
        assert_eq!(stale_build_src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            stale_build_src
                .notes
                .iter()
                .any(|n| n.contains("ignored cached Gradle probe") && n.contains("Conventions.kt")),
            "expected buildSrc staleness note, got {:?}",
            stale_build_src.notes
        );

        // 2. Restore `buildSrc/` mtime, then edit a `build-logic/` script -> also invalidates!
        set_mtime(&build_src_kt, old);
        set_mtime(&build_logic_kts, future);
        let (_, stale_build_logic) = resolve_project_classpath(&sub);
        assert_eq!(stale_build_logic.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            stale_build_logic
                .notes
                .iter()
                .any(|n| n.contains("ignored cached Gradle probe") && n.contains("app.gradle.kts")),
            "expected build-logic staleness note, got {:?}",
            stale_build_logic.notes
        );
    }

    #[test]
    fn x_stat_03_subproject_build_input_change_invalidates_cached_gradle_probe() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let root_settings = root.join("settings.gradle.kts");
        let root_build = root.join("build.gradle");
        let lib_build = root.join("lib/build.gradle");
        let auth_build = root.join("services/auth/build.gradle.kts");
        let auth_props = root.join("services/auth/gradle.properties");
        let auth_toml = root.join("services/auth/gradle/libs.versions.toml");
        let ignored_files = [
            root.join("lib/build/tmp/build.gradle"),
            root.join("lib/.gradle/build.gradle"),
            root.join(".git/build.gradle"),
            root.join("target/build.gradle"),
            root.join("node_modules/pkg/build.gradle"),
            root.join("lib/src/main/java/Lib.java"),
        ];

        fs::write(&root_settings, "include(\":lib\", \":services:auth\")\n").unwrap();
        fs::write(&root_build, "dependencies { implementation project(':lib') }\n").unwrap();
        for p in [&lib_build, &auth_build, &auth_props, &auth_toml] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "// subproject input\n").unwrap();
        }
        for p in &ignored_files {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "// ignored\n").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("lib/root_loop")).unwrap();

        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
        }]);
        let cached = cache.join("root-probe.json");
        let probe_bytes = serde_json::to_vec(&record).unwrap();

        let set_mtime = |path: &Path, t: std::time::SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };

        let now = std::time::SystemTime::now();
        let old = now - std::time::Duration::from_secs(3600);
        let future = now + std::time::Duration::from_secs(3600);

        for p in [
            &root_settings,
            &root_build,
            &lib_build,
            &auth_build,
            &auth_props,
            &auth_toml,
        ] {
            set_mtime(p, old);
        }
        // Newer files under build/, .gradle/, .git/, target/, node_modules/, and regular .java sources must NOT invalidate.
        for p in &ignored_files {
            set_mtime(p, future);
        }

        fs::write(&cached, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &cached, &probe_bytes, &[&root]).unwrap();

        let (entries, valid_src) = resolve_project_classpath(&root);
        assert_eq!(valid_src.kind, ClasspathSourceKind::CachedGradleProbe);
        assert_eq!(entries, vec![root.join("build/classes/java/test"), dep.clone()]);

        // Modifying each subproject build input invalidates the root project's cached Gradle probe.
        for (changed_path, expected_name) in [
            (&lib_build, "lib/build.gradle"),
            (&auth_build, "services/auth/build.gradle.kts"),
            (&auth_props, "services/auth/gradle.properties"),
            (&auth_toml, "services/auth/gradle/libs.versions.toml"),
        ] {
            set_mtime(changed_path, future);
            let (_, stale) = resolve_project_classpath(&root);
            assert_eq!(
                stale.kind,
                ClasspathSourceKind::HeuristicDiscovery,
                "expected stale probe after touching {expected_name}, got notes: {:?}",
                stale.notes
            );
            assert!(
                stale.notes.iter().any(|n| {
                    n.contains("ignored cached Gradle probe") && n.contains(expected_name)
                }),
                "expected staleness note mentioning {expected_name}, got {:?}",
                stale.notes
            );
            set_mtime(changed_path, old);
        }
    }

    #[test]
    fn aa_stat_01_duplicate_jar_class_entries_retain_last_entry_matching_zipfile() {
        let dir = tempdir().unwrap();

        let foo_with_method = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "newMethod",
                descriptor: "()V",
            }],
            false,
        );
        let foo_without_method = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[],
            false,
        );

        // 1. Duplicate base entry: first has `newMethod`, last lacks it -> ZipFile loads last -> linkage error!
        let dup_missing_last = dir.path().join("dup-missing-last.jar");
        fs::write(
            &dup_missing_last,
            build_stored_jar(&[
                ("com/acme/Foo.class", &foo_with_method),
                ("com/acme/Foo.class", &foo_without_method),
            ]),
        )
        .unwrap();
        let rep_missing = audit_classpath(
            &[dup_missing_last.clone()],
            &["com.acme.Foo#newMethod()V".to_string()],
        )
        .unwrap();
        assert_eq!(rep_missing.resolutions[0].winner_has_member, Some(false));
        assert_eq!(
            rep_missing.compute_verdict(false),
            ClasspathAuditVerdict::Conflict
        );

        // 2. Duplicate base entry in reverse order: first lacks it, last has it -> passes.
        let dup_present_last = dir.path().join("dup-present-last.jar");
        fs::write(
            &dup_present_last,
            build_stored_jar(&[
                ("com/acme/Foo.class", &foo_without_method),
                ("com/acme/Foo.class", &foo_with_method),
            ]),
        )
        .unwrap();
        let rep_present = audit_classpath(
            &[dup_present_last],
            &["com.acme.Foo#newMethod()V".to_string()],
        )
        .unwrap();
        assert_eq!(rep_present.resolutions[0].winner_has_member, Some(true));
        assert_eq!(
            rep_present.compute_verdict(false),
            ClasspathAuditVerdict::Clean
        );

        // 3. Multi-release JAR with duplicate v17 entries: retains last v17 entry, while still
        //    preferring v17 over base even if base appears after v17.
        let mr_dup = dir.path().join("mr-dup.jar");
        fs::write(
            &mr_dup,
            build_stored_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
                ),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_with_method),
                (
                    "META-INF/versions/17/com/acme/Foo.class",
                    &foo_without_method,
                ),
                ("com/acme/Foo.class", &foo_with_method),
            ]),
        )
        .unwrap();
        let rep_mr = audit_classpath_with_release(
            &[mr_dup],
            &["com.acme.Foo#newMethod()V".to_string()],
            false,
            Some(21),
        )
        .unwrap();
        assert_eq!(rep_mr.resolutions[0].winner_has_member, Some(false));

        // 4. Cross-JAR duplicate detection uses the last entry from `dup-missing-last.jar` (without method).
        let other_jar = dir.path().join("other.jar");
        fs::write(
            &other_jar,
            build_stored_jar(&[("com/acme/Foo.class", &foo_with_method)]),
        )
        .unwrap();
        let cross_rep = audit_classpath(&[dup_missing_last, other_jar], &[]).unwrap();
        assert_eq!(cross_rep.conflicting_duplicates, 1);
        let abi = cross_rep.duplicates[0].abi_diff.as_ref().unwrap();
        assert_eq!(abi.diffs[0].missing_methods, vec!["newMethod()V"]);
    }

    #[test]
    fn aa_stat_02_applied_gradle_scripts_invalidate_cached_gradle_probe() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let root_settings = root.join("settings.gradle.kts");
        let root_build = root.join("build.gradle.kts");
        let root_applied = root.join("dependencies.gradle");
        let nested_applied_kts = root.join("gradle/conventions.gradle.kts");
        let sub_applied = root.join("services/billing/extra.gradle");
        let ignored_build_dir = root.join("services/billing/build/tmp/dependencies.gradle");

        fs::write(&root_settings, "include(\":services:billing\")\n").unwrap();
        fs::write(&root_build, "apply(from = \"dependencies.gradle\")\n").unwrap();
        for p in [&root_applied, &nested_applied_kts, &sub_applied, &ignored_build_dir] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "// script\n").unwrap();
        }

        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
        }]);
        let cached = cache.join("probe.json");
        let probe_bytes = serde_json::to_vec(&record).unwrap();

        let set_mtime = |path: &Path, t: std::time::SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };

        let now = std::time::SystemTime::now();
        let old = now - std::time::Duration::from_secs(3600);
        let future = now + std::time::Duration::from_secs(3600);

        for p in [
            &root_settings,
            &root_build,
            &root_applied,
            &nested_applied_kts,
            &sub_applied,
        ] {
            set_mtime(p, old);
        }
        set_mtime(&ignored_build_dir, future);

        fs::write(&cached, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &cached, &probe_bytes, &[&root]).unwrap();

        let (entries, valid_src) = resolve_project_classpath(&root);
        assert_eq!(valid_src.kind, ClasspathSourceKind::CachedGradleProbe);
        assert_eq!(entries, vec![root.join("build/classes/java/test"), dep.clone()]);

        for (changed_path, expected_name) in [
            (&root_applied, "dependencies.gradle"),
            (&nested_applied_kts, "gradle/conventions.gradle.kts"),
            (&sub_applied, "services/billing/extra.gradle"),
        ] {
            set_mtime(changed_path, future);
            let (_, stale) = resolve_project_classpath(&root);
            assert_eq!(
                stale.kind,
                ClasspathSourceKind::HeuristicDiscovery,
                "expected stale probe after touching {expected_name}, got notes: {:?}",
                stale.notes
            );
            assert!(
                stale.notes.iter().any(|n| {
                    n.contains("ignored cached Gradle probe") && n.contains(expected_name)
                }),
                "expected staleness note mentioning {expected_name}, got {:?}",
                stale.notes
            );
            set_mtime(changed_path, old);
        }
    }

    #[test]
    fn ab_stat_03_deleting_optional_gradle_script_invalidates_cached_gradle_probe() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let root_build = root.join("build.gradle");
        let optional_gradle = root.join("optional.gradle");
        fs::write(
            &root_build,
            "if (file('optional.gradle').exists()) { apply from: 'optional.gradle' }\n",
        )
        .unwrap();
        fs::write(&optional_gradle, "dependencies {}\n").unwrap();

        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
        }]);
        let cached = cache.join("probe.json");
        let probe_bytes = serde_json::to_vec(&record).unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for p in [&root_build, &optional_gradle] {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        fs::write(&cached, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &cached, &probe_bytes, &[&root]).unwrap();

        // First lookup succeeds with persisted v2 build-input inventory sidecar.
        let (entries, hit_src) = resolve_project_classpath(&root);
        assert_eq!(hit_src.kind, ClasspathSourceKind::CachedGradleProbe);
        assert_eq!(entries, vec![root.join("build/classes/java/test"), dep.clone()]);

        // Deleting `optional.gradle` invalidates the cached probe even without touching `build.gradle`.
        fs::remove_file(&optional_gradle).unwrap();
        let (_, deleted_src) = resolve_project_classpath(&root);
        assert_eq!(deleted_src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            deleted_src.notes.iter().any(|n| {
                n.contains("ignored cached Gradle probe") && n.contains("optional.gradle")
            }),
            "expected staleness note mentioning optional.gradle, got {:?}",
            deleted_src.notes
        );

        // Embedded `build_inputs` inventory (with SHA-256 digests) also invalidates when an input is deleted.
        let build_raw = fs::read(&root_build).unwrap();
        let build_meta = fs::metadata(&root_build).unwrap();
        let embedded_file = cache.join("embedded.json");
        let embedded_rec = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
            "build_inputs_schema_version": PROBE_INPUT_INVENTORY_SCHEMA_VERSION,
            "build_inputs": [
                {
                    "rel_path": "build.gradle",
                    "len": build_meta.len(),
                    "modified_nanos": system_time_nanos(build_meta.modified().unwrap()),
                    "sha256": sha256_prefixed(&build_raw),
                },
                {
                    "rel_path": "optional.gradle",
                    "len": 15,
                    "modified_nanos": system_time_nanos(old),
                    "sha256": sha256_prefixed(b"dependencies {}\n"),
                }
            ]
        }]);
        fs::remove_file(&cached).unwrap();
        let _ = fs::remove_file(probe_inventory_sidecar_path(&cached));
        fs::write(&embedded_file, serde_json::to_vec(&embedded_rec).unwrap()).unwrap();
        let (_, embedded_stale) = resolve_project_classpath(&root);
        assert_eq!(embedded_stale.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(embedded_stale
            .notes
            .iter()
            .any(|n| n.contains("optional.gradle")));
    }

    #[test]
    fn ab_stat_04_duplicate_jar_resources_retain_last_entry_matching_zipfile() {
        let dir = tempdir().unwrap();
        let dup_jar = dir.path().join("dup-res.jar");
        fs::write(
            &dup_jar,
            build_stored_jar(&[
                ("config.properties", b"mode=first\n"),
                ("config.properties", b"mode=last\n"),
            ]),
        )
        .unwrap();

        let same_as_first = dir.path().join("first.jar");
        fs::write(
            &same_as_first,
            build_stored_jar(&[("config.properties", b"mode=first\n")]),
        )
        .unwrap();
        let same_as_last = dir.path().join("last.jar");
        fs::write(
            &same_as_last,
            build_stored_jar(&[("config.properties", b"mode=last\n")]),
        )
        .unwrap();

        let rep_vs_first = audit_classpath(&[dup_jar.clone(), same_as_first], &[]).unwrap();
        assert_eq!(rep_vs_first.duplicates.len(), 1);
        assert!(
            rep_vs_first.duplicates[0].bytes_differ,
            "dup_jar must retain last entry ('mode=last'), differing from 'mode=first'"
        );

        let rep_vs_last = audit_classpath(&[dup_jar, same_as_last], &[]).unwrap();
        assert_eq!(rep_vs_last.duplicates.len(), 1);
        assert!(
            !rep_vs_last.duplicates[0].bytes_differ,
            "dup_jar must match 'mode=last' cleanly"
        );
    }

    #[test]
    fn ab_stat_05_multi_release_selects_ordinary_resources_without_versioning_meta_inf() {
        let dir = tempdir().unwrap();
        let mr_jar = dir.path().join("mr-res.jar");
        fs::write(
            &mr_jar,
            build_stored_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
                ),
                ("cfg/app.properties", b"ver=base\n"),
                ("META-INF/versions/11/cfg/app.properties", b"ver=11\n"),
                (
                    "META-INF/versions/17/cfg/app.properties",
                    b"ver=17-first\n",
                ),
                (
                    "META-INF/versions/17/cfg/app.properties",
                    b"ver=17-last\n",
                ),
                ("META-INF/versions/21/cfg/app.properties", b"ver=21\n"),
                ("META-INF/services/com.acme.Spi", b"base.Impl\n"),
                (
                    "META-INF/versions/17/META-INF/services/com.acme.Spi",
                    b"v17.Impl\n",
                ),
            ]),
        )
        .unwrap();

        let expected_17_jar = dir.path().join("expect-17.jar");
        fs::write(
            &expected_17_jar,
            build_stored_jar(&[
                ("cfg/app.properties", b"ver=17-last\n"),
                ("META-INF/services/com.acme.Spi", b"base.Impl\n"),
            ]),
        )
        .unwrap();

        // Target release 17 selects last v17 ordinary resource under logical name `cfg/app.properties`,
        // ignores v21, and refuses to version `META-INF/services/com.acme.Spi`.
        let rep_17 = audit_classpath_with_release(
            &[mr_jar.clone(), expected_17_jar],
            &[],
            true,
            Some(17),
        )
        .unwrap();
        let app_dup = rep_17
            .duplicates
            .iter()
            .find(|d| d.resource_path == "cfg/app.properties")
            .expect("logical cfg/app.properties duplicate expected");
        assert!(!app_dup.bytes_differ);
        let spi_dup = rep_17
            .duplicates
            .iter()
            .find(|d| d.resource_path == "META-INF/services/com.acme.Spi")
            .expect("base META-INF/services/com.acme.Spi duplicate expected");
        assert!(
            !spi_dup.bytes_differ,
            "META-INF/versions/17/META-INF/... must never override META-INF itself"
        );

        // Target release 8 falls back to base `cfg/app.properties` (`ver=base`).
        let expected_8_jar = dir.path().join("expect-8.jar");
        fs::write(
            &expected_8_jar,
            build_stored_jar(&[("cfg/app.properties", b"ver=base\n")]),
        )
        .unwrap();
        let rep_8 =
            audit_classpath_with_release(&[mr_jar, expected_8_jar], &[], false, Some(8)).unwrap();
        assert_eq!(rep_8.duplicates.len(), 1);
        assert_eq!(rep_8.duplicates[0].resource_path, "cfg/app.properties");
        assert!(!rep_8.duplicates[0].bytes_differ);
    }

    #[test]
    fn ab_stat_06_rejects_leading_slash_class_and_manifest_entries() {
        assert_eq!(classify_jar_class_entry("/p/C.class"), None);
        assert_eq!(
            classify_jar_class_entry("META-INF/versions/17//p/C.class"),
            None
        );
        assert!(!is_manifest_path("/META-INF/MANIFEST.MF"));

        let dir = tempdir().unwrap();
        let legit = build_minimal_class(
            "p/C",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "ok",
                descriptor: "()V",
            }],
            false,
        );
        let bogus = build_minimal_class("p/C", "java/lang/Object", &[], &[], &[], false);

        // 1. `/p/C.class` must not overwrite legitimate `p/C.class`.
        let shadow_jar = dir.path().join("shadow.jar");
        fs::write(
            &shadow_jar,
            build_stored_jar(&[("p/C.class", &legit), ("/p/C.class", &bogus)]),
        )
        .unwrap();
        let rep_shadow = audit_classpath(&[shadow_jar], &["p.C#ok()V".to_string()]).unwrap();
        assert_eq!(rep_shadow.resolutions[0].winner_has_member, Some(true));

        // 2. `/p/C.class` alone must not satisfy lookup for `p.C`, and `/META-INF/MANIFEST.MF`
        //    must not activate Multi-Release mode.
        let mr_only = build_minimal_class(
            "p/MrOnly",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "ok",
                descriptor: "()V",
            }],
            false,
        );
        let leading_only = dir.path().join("leading-only.jar");
        fs::write(
            &leading_only,
            build_stored_jar(&[
                (
                    "/META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
                ),
                ("/p/C.class", &legit),
                ("META-INF/versions/17/p/MrOnly.class", &mr_only),
            ]),
        )
        .unwrap();
        let rep_only = audit_classpath(
            &[leading_only],
            &["p.C#ok()V".to_string(), "p.MrOnly#ok()V".to_string()],
        )
        .unwrap();
        assert!(!rep_only.resolutions[0].class_found);
        assert!(!rep_only.resolutions[1].class_found);

        let slash_class_only = dir.path().join("slash-class-only.jar");
        fs::write(
            &slash_class_only,
            build_stored_jar(&[("/p/C.class", &legit)]),
        )
        .unwrap();
        let rep_slash_class =
            audit_classpath(&[slash_class_only], &["p.C#ok()V".to_string()]).unwrap();
        assert!(!rep_slash_class.resolutions[0].class_found);
        assert_eq!(rep_slash_class.resources_indexed, 0);
    }

    #[test]
    fn ab_stat_07_validates_this_class_against_expected_internal_name_in_linkage_resolution() {
        let dir = tempdir().unwrap();

        let spoofed = build_minimal_class(
            "com/acme/Other",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "secret",
                descriptor: "()V",
            }],
            false,
        );
        let spoofed_base = build_minimal_class(
            "com/acme/WrongBase",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "fromBase",
                descriptor: "()V",
            }],
            false,
        );
        let child = build_minimal_class(
            "com/acme/Child",
            "com/acme/SpoofedBase",
            &[],
            &[],
            &[],
            false,
        );

        let jar = dir.path().join("spoofed.jar");
        fs::write(
            &jar,
            build_stored_jar(&[
                ("com/acme/Spoofed.class", &spoofed),
                ("com/acme/SpoofedBase.class", &spoofed_base),
                ("com/acme/Child.class", &child),
            ]),
        )
        .unwrap();

        let rep = audit_classpath(
            &[jar],
            &[
                "com.acme.Spoofed#secret()V".to_string(),
                "com.acme.Child#fromBase()V".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(rep.resolutions[0].winner_has_member, None);
        assert!(rep.resolutions[0].diagnosis.contains("UNKNOWN"));
        assert_eq!(rep.resolutions[1].winner_has_member, None);
        assert!(rep.resolutions[1].diagnosis.contains("UNKNOWN"));
        assert!(rep.resolutions[1]
            .diagnosis
            .contains("com/acme/SpoofedBase"));
    }

    #[test]
    fn ac_stat_06_preserves_literal_backslashes_in_zip_entries_and_classifies_forward_slash_only() {
        assert_eq!(classify_jar_class_entry("p\\C.class"), None);
        assert_eq!(classify_jar_class_entry("\\p\\C.class"), None);
        assert_eq!(
            classify_jar_class_entry("META-INF\\versions\\17\\p\\C.class"),
            None
        );
        assert_eq!(
            classify_jar_class_entry("META-INF/versions/17/p\\C.class"),
            None
        );
        assert_eq!(
            classify_jar_class_entry("p/C.class"),
            Some((0, "p/C.class".to_string()))
        );
        assert!(!is_manifest_path("META-INF\\MANIFEST.MF"));
        assert!(!is_manifest_path("meta-inf\\manifest.mf"));
        assert!(is_manifest_path("META-INF/MANIFEST.MF"));

        let dir = tempdir().unwrap();
        let legit = build_minimal_class(
            "p/C",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "ok",
                descriptor: "()V",
            }],
            false,
        );
        let bogus = build_minimal_class("p/C", "java/lang/Object", &[], &[], &[], false);
        let mr_only = build_minimal_class(
            "p/MrOnly",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "ok",
                descriptor: "()V",
            }],
            false,
        );

        // 1. `p\C.class` must neither overwrite nor duplicate `p/C.class`, and literal `\`
        //    resources stay distinct from forward-slash resources.
        let mixed_jar = dir.path().join("mixed.jar");
        fs::write(
            &mixed_jar,
            build_stored_jar(&[
                ("p/C.class", &legit),
                ("p\\C.class", &bogus),
                ("cfg\\app.properties", b"kind=backslash\n"),
                ("cfg/app.properties", b"kind=slash\n"),
            ]),
        )
        .unwrap();
        let rep_mixed = audit_classpath(&[mixed_jar.clone()], &["p.C#ok()V".to_string()]).unwrap();
        assert_eq!(rep_mixed.resolutions[0].winner_has_member, Some(true));
        assert!(rep_mixed.duplicates.is_empty(), "{:?}", rep_mixed.duplicates);
        assert_eq!(rep_mixed.resources_indexed, 4);

        // Duplicate `cfg\app.properties` across two JARs preserves literal `\` in resource_path.
        let other_bs = dir.path().join("other-bs.jar");
        fs::write(
            &other_bs,
            build_stored_jar(&[("cfg\\app.properties", b"kind=other\n")]),
        )
        .unwrap();
        let rep_dup = audit_classpath(&[mixed_jar, other_bs], &[]).unwrap();
        assert_eq!(rep_dup.duplicates.len(), 1);
        assert_eq!(rep_dup.duplicates[0].resource_path, "cfg\\app.properties");
        assert!(rep_dup.duplicates[0].bytes_differ);

        // 2. `META-INF\MANIFEST.MF` must not enable Multi-Release, and `p\C.class` alone does
        //    not satisfy lookup for `p.C`.
        let bs_only_jar = dir.path().join("bs-only.jar");
        fs::write(
            &bs_only_jar,
            build_stored_jar(&[
                (
                    "META-INF\\MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
                ),
                ("p\\C.class", &legit),
                ("META-INF/versions/17/p/MrOnly.class", &mr_only),
            ]),
        )
        .unwrap();
        let rep_bs_only = audit_classpath(
            &[bs_only_jar],
            &["p.C#ok()V".to_string(), "p.MrOnly#ok()V".to_string()],
        )
        .unwrap();
        assert!(!rep_bs_only.resolutions[0].class_found);
        assert!(!rep_bs_only.resolutions[1].class_found);
    }

    #[test]
    fn ac_stat_03_rejects_inventory_less_probes_and_catches_deletion_before_first_lookup() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let root_build = root.join("build.gradle");
        let optional_gradle = root.join("optional.gradle");
        fs::write(&root_build, "apply from: 'optional.gradle'\n").unwrap();
        fs::write(&optional_gradle, "dependencies {}\n").unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for p in [&root_build, &optional_gradle] {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();

        // 1. An inventory-less probe (no `.inputs` sidecar and no embedded `build_inputs`) MUST be
        //    rejected rather than lazily treated as fresh.
        let no_inv = cache.join("no-inv.json");
        fs::write(&no_inv, &probe_bytes).unwrap();
        let (_, no_inv_src) = resolve_project_classpath(&root);
        assert_eq!(no_inv_src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            no_inv_src
                .notes
                .iter()
                .any(|n| n.contains("no build-input inventory")),
            "expected missing-inventory rejection note, got {:?}",
            no_inv_src.notes
        );
        assert!(
            !probe_inventory_sidecar_path(&no_inv).exists(),
            "missing inventory must never be lazily fabricated on lookup"
        );

        // 2. When inventory IS persisted at probe production time and `optional.gradle` is deleted
        //    BEFORE the very first lookup, the lookup must reject the probe immediately.
        fs::remove_file(&no_inv).unwrap();
        let with_inv = cache.join("with-inv.json");
        fs::write(&with_inv, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &with_inv, &probe_bytes, &[&root]).unwrap();
        fs::remove_file(&optional_gradle).unwrap();

        let (_, deleted_before_lookup) = resolve_project_classpath(&root);
        assert_eq!(
            deleted_before_lookup.kind,
            ClasspathSourceKind::HeuristicDiscovery
        );
        assert!(
            deleted_before_lookup
                .notes
                .iter()
                .any(|n| n.contains("ignored cached Gradle probe") && n.contains("optional.gradle")),
            "expected deletion note on first lookup, got {:?}",
            deleted_before_lookup.notes
        );
    }

    #[test]
    fn ac_stat_04_catches_same_length_mtime_preserving_edits_and_rejects_legacy_schemas() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let build_file = root.join("build.gradle");
        let applied_file = root.join("deps.gradle");
        fs::write(&build_file, "apply from: 'deps.gradle'\n").unwrap();
        fs::write(&applied_file, "ext.dep = 'v1'\n").unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let set_mtime = |path: &Path, t: std::time::SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        set_mtime(&build_file, old);
        set_mtime(&applied_file, old);

        let dep = root.join("deps/lib-1.0.jar");
        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        let probe_file = cache.join("probe.json");
        fs::write(&probe_file, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &probe_file, &probe_bytes, &[&root]).unwrap();

        // Baseline lookup hits.
        let (_, hit) = resolve_project_classpath(&root);
        assert_eq!(hit.kind, ClasspathSourceKind::CachedGradleProbe);

        // 1. Same-length mtime-preserving edit to `deps.gradle` MUST invalidate via SHA-256 digest!
        let before_len = fs::metadata(&applied_file).unwrap().len();
        fs::write(&applied_file, "ext.dep = 'v2'\n").unwrap();
        let after_len = fs::metadata(&applied_file).unwrap().len();
        assert_eq!(before_len, after_len);
        set_mtime(&applied_file, old);

        let (_, tampered_src) = resolve_project_classpath(&root);
        assert_eq!(tampered_src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            tampered_src
                .notes
                .iter()
                .any(|n| n.contains("ignored cached Gradle probe") && n.contains("deps.gradle")),
            "expected SHA-256 invalidation note, got {:?}",
            tampered_src.notes
        );

        // Restore `deps.gradle` -> hits again.
        fs::write(&applied_file, "ext.dep = 'v1'\n").unwrap();
        set_mtime(&applied_file, old);
        assert_eq!(
            resolve_project_classpath(&root).1.kind,
            ClasspathSourceKind::CachedGradleProbe
        );

        // 2. Legacy sidecar without `schema_version` / `sha256` MUST be rejected.
        let written_nanos = system_time_nanos(fs::metadata(&probe_file).unwrap().modified().unwrap());
        let legacy_sidecar = serde_json::json!({
            "probe_sha256": sha256_prefixed(&probe_bytes),
            "probe_written_nanos": written_nanos,
            "by_project": {
                root.to_string_lossy().into_owned(): [
                    {
                        "rel_path": "build.gradle",
                        "len": fs::metadata(&build_file).unwrap().len(),
                        "modified_nanos": system_time_nanos(old),
                    },
                    {
                        "rel_path": "deps.gradle",
                        "len": before_len,
                        "modified_nanos": system_time_nanos(old),
                    }
                ]
            }
        });
        fs::write(
            probe_inventory_sidecar_path(&probe_file),
            serde_json::to_vec(&legacy_sidecar).unwrap(),
        )
        .unwrap();
        let (_, legacy_sidecar_src) = resolve_project_classpath(&root);
        assert_eq!(
            legacy_sidecar_src.kind,
            ClasspathSourceKind::HeuristicDiscovery
        );
        assert!(
            legacy_sidecar_src
                .notes
                .iter()
                .any(|n| n.contains("legacy schema")),
            "expected legacy sidecar rejection note, got {:?}",
            legacy_sidecar_src.notes
        );

        // 3. Legacy embedded `build_inputs` without `sha256` MUST be rejected.
        let _ = fs::remove_file(&probe_file);
        let _ = fs::remove_file(probe_inventory_sidecar_path(&probe_file));
        let legacy_embedded = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), dep],
            "task_path": ":test",
            "project_dir": root,
            "build_inputs": [
                {
                    "rel_path": "build.gradle",
                    "len": fs::metadata(&build_file).unwrap().len(),
                    "modified_nanos": system_time_nanos(old),
                },
                {
                    "rel_path": "deps.gradle",
                    "len": before_len,
                    "modified_nanos": system_time_nanos(old),
                }
            ]
        }]);
        fs::write(
            cache.join("legacy-embedded.json"),
            serde_json::to_vec(&legacy_embedded).unwrap(),
        )
        .unwrap();
        let (_, legacy_embedded_src) = resolve_project_classpath(&root);
        assert_eq!(
            legacy_embedded_src.kind,
            ClasspathSourceKind::HeuristicDiscovery
        );
        assert!(
            legacy_embedded_src
                .notes
                .iter()
                .any(|n| n.contains("legacy schema")),
            "expected legacy embedded rejection note, got {:?}",
            legacy_embedded_src.notes
        );
    }

    #[test]
    fn ad_stat_05_06_07_inventory_tracks_lockfiles_local_jar_dirs_and_build_logic_src_build_dirs() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let write_old = |rel: &str, content: &str, t: std::time::SystemTime| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, content).unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
            p
        };

        let now = std::time::SystemTime::now();
        let old = now - std::time::Duration::from_secs(3600);
        let future = now + std::time::Duration::from_secs(3600);

        write_old("settings.gradle.kts", "include(\":app\")\n", old);
        write_old("build.gradle.kts", "", old);
        write_old("app/build.gradle.kts", "", old);
        let root_lock = write_old("gradle.lockfile", "com.acme:a:1.0\n", old);
        let sub_lock = write_old("app/gradle.lockfile", "com.acme:b:1.0\n", old);
        let root_dep_lock = write_old(
            "gradle/dependency-locks/compileClasspath.lockfile",
            "com.acme:c:1.0\n",
            old,
        );
        let sub_dep_lock = write_old(
            "app/gradle/dependency-locks/testRuntimeClasspath.lockfile",
            "com.acme:d:1.0\n",
            old,
        );

        write_old("libs/a.jar", "a-v1", old);
        let custom_jar = write_old("vendor-jars/v1.jar", "v-v1", old);

        let bs_build_src = write_old(
            "buildSrc/src/main/java/com/acme/build/BuildRule.java",
            "package com.acme.build;\n",
            old,
        );
        let bs_target_src = write_old(
            "buildSrc/src/main/kotlin/target/TargetRule.kt",
            "package target\n",
            old,
        );
        let bl_build_src = write_old(
            "build-logic/conventions/src/main/kotlin/com/acme/build/Conv.kt",
            "package com.acme.build\n",
            old,
        );
        let bs_out = write_old("buildSrc/build/libs/buildSrc.jar", "out", future);
        let bl_out = write_old("build-logic/conventions/build/classes/Conv.class", "out", future);

        let record = serde_json::json!([{
            "classpath": [
                root.join("app/build/classes/java/test"),
                root.join("libs/a.jar"),
                custom_jar
            ],
            "task_path": ":app:test",
            "project_dir": root.join("app"),
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        let probe_file = cache.join("probe.json");
        fs::write(&probe_file, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &probe_file, &probe_bytes, &[&root.join("app")])
            .unwrap();

        assert_eq!(
            resolve_project_classpath(&root.join("app")).1.kind,
            ClasspathSourceKind::CachedGradleProbe
        );
        assert!(cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root.join("app")]
        ));
        // Outputs under `buildSrc/build` and `build-logic/conventions/build` do not invalidate.
        assert!(bs_out.exists() && bl_out.exists());

        // AD-STAT-05: editing any lockfile (including same-length mtime-preserving edits) invalidates.
        for (path, label) in [
            (&root_lock, "gradle.lockfile"),
            (&sub_lock, "app/gradle.lockfile"),
            (
                &root_dep_lock,
                "gradle/dependency-locks/compileClasspath.lockfile",
            ),
            (
                &sub_dep_lock,
                "app/gradle/dependency-locks/testRuntimeClasspath.lockfile",
            ),
        ] {
            let orig = fs::read_to_string(path).unwrap();
            let edited = orig.replace(":1.0", ":2.0");
            assert_eq!(orig.len(), edited.len());
            fs::write(path, edited).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();

            let (_, src) = resolve_project_classpath(&root.join("app"));
            assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
            assert!(
                src.notes
                    .iter()
                    .any(|n| n.contains("ignored cached Gradle probe") && n.contains(label)),
                "expected lockfile invalidation note for {label}, got {:?}",
                src.notes
            );
            assert!(!cached_gradle_probe_inventory_is_fresh(
                &root,
                &probe_file,
                &probe_bytes,
                &[&root.join("app")]
            ));

            fs::write(path, orig).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        // AD-STAT-07: editing files inside `buildSrc/src/.../build/`, `buildSrc/src/.../target/`,
        // or `build-logic/conventions/src/.../build/` invalidates instead of being pruned.
        for (path, needle) in [
            (&bs_build_src, "BuildRule.java"),
            (&bs_target_src, "TargetRule.kt"),
            (&bl_build_src, "Conv.kt"),
        ] {
            let orig = fs::read_to_string(path).unwrap();
            fs::write(path, format!("{orig}// change\n")).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();

            let (_, src) = resolve_project_classpath(&root.join("app"));
            assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
            assert!(
                src.notes
                    .iter()
                    .any(|n| n.contains("ignored cached Gradle probe") && n.contains(needle)),
                "expected build-logic src/build invalidation for {needle}, got {:?}",
                src.notes
            );
            assert!(!cached_gradle_probe_inventory_is_fresh(
                &root,
                &probe_file,
                &probe_bytes,
                &[&root.join("app")]
            ));

            fs::write(path, orig).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        // AD-STAT-06: adding `libs/b.jar`, `app/libs/c.jar`, or `vendor-jars/v2.jar` invalidates
        // both `resolve_project_classpath` and `cached_gradle_probe_inventory_is_fresh`.
        for added_rel in ["libs/b.jar", "app/libs/c.jar", "vendor-jars/v2.jar"] {
            let added = write_old(added_rel, "new-jar", old);
            let (_, src) = resolve_project_classpath(&root.join("app"));
            assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
            assert!(
                src.notes
                    .iter()
                    .any(|n| n.contains("ignored cached Gradle probe") && n.contains(added_rel)),
                "expected local jar addition invalidation for {added_rel}, got {:?}",
                src.notes
            );
            assert!(!cached_gradle_probe_inventory_is_fresh(
                &root,
                &probe_file,
                &probe_bytes,
                &[&root.join("app")]
            ));
            fs::remove_file(added).unwrap();
        }

        // Restored -> valid again.
        assert_eq!(
            resolve_project_classpath(&root.join("app")).1.kind,
            ClasspathSourceKind::CachedGradleProbe
        );
    }

    #[cfg(unix)]
    #[test]
    fn ae_stat_09_preserves_unix_backslash_inventory_keys_and_bumps_schema_v3() {
        assert_eq!(PROBE_INPUT_INVENTORY_SCHEMA_VERSION, 3);

        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let now = std::time::SystemTime::now();
        let old = now - std::time::Duration::from_secs(3600);
        let write_old = |rel: &str, text: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
            p
        };

        write_old("settings.gradle", "rootProject.name = 'ae09'\n");
        write_old("build.gradle", "// root\n");
        // Distinct Unix paths: nested `foo/bar.gradle` AND single filename `foo\bar.gradle`.
        write_old("foo/bar.gradle", "// nested\n");
        let bs_file = write_old("foo\\bar.gradle", "// backslash-name\n");

        let inputs = collect_gradle_build_inputs(&root, &root, &[], &[]);
        assert!(inputs.contains_key("foo/bar.gradle"), "{:?}", inputs.keys().collect::<Vec<_>>());
        assert!(inputs.contains_key("foo\\bar.gradle"), "{:?}", inputs.keys().collect::<Vec<_>>());

        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test")],
            "task_path": ":test",
            "project_dir": root,
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        let probe_file = cache.join("probe.json");
        fs::write(&probe_file, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &probe_file, &probe_bytes, &[&root]).unwrap();
        assert!(cached_gradle_probe_inventory_is_fresh(&root, &probe_file, &probe_bytes, &[&root]));

        // Same-length mtime-preserving mutation to `foo\bar.gradle` invalidates without colliding
        // with `foo/bar.gradle`.
        fs::write(&bs_file, "// MUTATED-NAME!\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&bs_file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!cached_gradle_probe_inventory_is_fresh(&root, &probe_file, &probe_bytes, &[&root]));

        // Restore v2-unmigrated sidecar check: schema version 2 must be rejected cleanly.
        fs::write(&bs_file, "// backslash-name\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&bs_file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let sidecar_path = probe_inventory_sidecar_path(&probe_file);
        let mut v2: serde_json::Value =
            serde_json::from_slice(&fs::read(&sidecar_path).unwrap()).unwrap();
        v2["schema_version"] = serde_json::json!(2);
        fs::write(&sidecar_path, serde_json::to_vec(&v2).unwrap()).unwrap();
        let (_, src) = resolve_project_classpath(&root);
        assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(src.notes.iter().any(|n| n.contains("legacy schema version 2")));
    }

    #[test]
    fn ae_stat_08_empty_dependency_dirs_invalidate_cached_probe_on_first_jar() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let vendor = root.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"ae08\"\n").unwrap();
        fs::write(
            root.join("build.gradle.kts"),
            "dependencies { testImplementation(fileTree(\"vendor\")) }\n",
        )
        .unwrap();

        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test")],
            "task_path": ":test",
            "project_dir": root,
            "dependency_dirs": [vendor],
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        let probe_file = cache.join("probe.json");
        fs::write(&probe_file, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &probe_file, &probe_bytes, &[&root]).unwrap();

        assert!(cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));
        assert_eq!(
            resolve_project_classpath(&root).1.kind,
            ClasspathSourceKind::CachedGradleProbe
        );

        // Adding the very first JAR into the previously empty `vendor` tree invalidates both checks.
        let sub = vendor.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("first.jar"), b"jar-bytes").unwrap();
        assert!(!cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));
        let (_, src) = resolve_project_classpath(&root);
        assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            src.notes
                .iter()
                .any(|n| n.contains("vendor/sub/first.jar") || n.contains("first.jar")),
            "{:?}",
            src.notes
        );
    }

    #[cfg(unix)]
    #[test]
    fn af_stat_06_symlinked_dependency_dir_retarget_invalidates_inventory_and_classpath_lookup() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let target_v1 = root.join("vendor-v1");
        let target_v2 = root.join("vendor-v2");
        fs::create_dir_all(&target_v1).unwrap();
        fs::create_dir_all(&target_v2).unwrap();
        let vendor_link = root.join("vendor");
        symlink(&target_v1, &vendor_link).unwrap();

        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"af06\"\n").unwrap();
        fs::write(root.join("build.gradle.kts"), "// deps\n").unwrap();

        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test")],
            "task_path": ":test",
            "project_dir": root,
            "dependency_dirs": [target_v1],
            "dependency_dir_targets": [{
                "path": vendor_link,
                "resolved": target_v1,
            }],
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        let probe_file = cache.join("probe.json");
        fs::write(&probe_file, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &probe_file, &probe_bytes, &[&root]).unwrap();

        assert!(cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));
        assert_eq!(
            resolve_project_classpath(&root).1.kind,
            ClasspathSourceKind::CachedGradleProbe
        );

        // Retarget symlink `vendor` from empty `vendor-v1` to empty `vendor-v2`: must invalidate!
        fs::remove_file(&vendor_link).unwrap();
        symlink(&target_v2, &vendor_link).unwrap();
        assert!(!cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));
        let (_, src) = resolve_project_classpath(&root);
        assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            src.notes
                .iter()
                .any(|n| n.contains("dependency directory") && n.contains("vendor-v2")),
            "{:?}",
            src.notes
        );
    }

    #[test]
    fn af_stat_07_accepts_zip_archives_in_local_parent_and_dependency_dirs() {
        let dir = tempdir().unwrap();
        let root = canonical_or_self(dir.path());
        let cache = root.join(".rewind-rt/cache/classpath");
        fs::create_dir_all(&cache).unwrap();

        let local_zip_dir = root.join("custom-libs");
        let vendor_dir = root.join("vendor");
        fs::create_dir_all(&local_zip_dir).unwrap();
        fs::create_dir_all(&vendor_dir).unwrap();
        let local_zip = local_zip_dir.join("bundle.zip");
        fs::write(&local_zip, b"zip-1").unwrap();
        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"af07\"\n").unwrap();
        fs::write(root.join("build.gradle.kts"), "// deps\n").unwrap();

        let record = serde_json::json!([{
            "classpath": [root.join("build/classes/java/test"), local_zip],
            "task_path": ":test",
            "project_dir": root,
            "dependency_dirs": [vendor_dir],
        }]);
        let probe_bytes = serde_json::to_vec(&record).unwrap();
        let probe_file = cache.join("probe.json");
        fs::write(&probe_file, &probe_bytes).unwrap();
        persist_cached_gradle_probe_inventory(&root, &probe_file, &probe_bytes, &[&root]).unwrap();

        assert!(cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));

        // 1. Adding a `.zip` sibling in a local classpath archive's parent dir invalidates.
        let sibling_zip = local_zip_dir.join("extra.zip");
        fs::write(&sibling_zip, b"zip-2").unwrap();
        assert!(!cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));
        fs::remove_file(&sibling_zip).unwrap();

        // 2. Adding a nested `.zip` in an initially empty `dependency_dirs` tree invalidates.
        let nested_dir = vendor_dir.join("nested");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(nested_dir.join("first.zip"), b"nested-zip").unwrap();
        assert!(!cached_gradle_probe_inventory_is_fresh(
            &root,
            &probe_file,
            &probe_bytes,
            &[&root]
        ));
        let (_, src) = resolve_project_classpath(&root);
        assert_eq!(src.kind, ClasspathSourceKind::HeuristicDiscovery);
        assert!(
            src.notes
                .iter()
                .any(|n| n.contains("vendor/nested/first.zip") || n.contains("first.zip")),
            "{:?}",
            src.notes
        );
    }

    #[test]
    fn af_stat_09_interface_object_lookup_enforces_public_instance_restriction_with_indexed_object() {
        let dir = tempdir().unwrap();

        let object_cls = build_minimal_class_with_flags(
            0x0021, // ACC_PUBLIC | ACC_SUPER
            "java/lang/Object",
            "",
            &[],
            &[],
            &[
                MemberSpec {
                    access_flags: 0x0001, // ACC_PUBLIC
                    name: "toString",
                    descriptor: "()Ljava/lang/String;",
                },
                MemberSpec {
                    access_flags: 0x0004, // ACC_PROTECTED (not public)
                    name: "clone",
                    descriptor: "()Ljava/lang/Object;",
                },
                MemberSpec {
                    access_flags: 0x0004, // ACC_PROTECTED (not public)
                    name: "finalize",
                    descriptor: "()V",
                },
                MemberSpec {
                    access_flags: 0x0009, // ACC_PUBLIC | ACC_STATIC (not instance)
                    name: "registerNatives",
                    descriptor: "()V",
                },
            ],
            false,
        );
        let iface = build_minimal_class_with_flags(
            0x0601, // ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT
            "p/I",
            "java/lang/Object",
            &[],
            &[],
            &[],
            false,
        );
        let sub_cls = build_minimal_class("p/C", "java/lang/Object", &["p/I"], &[], &[], false);

        let rt_jar = dir.path().join("rt.jar");
        let app_jar = dir.path().join("app.jar");
        fs::write(&rt_jar, build_stored_jar(&[("java/lang/Object.class", &object_cls)])).unwrap();
        fs::write(
            &app_jar,
            build_stored_jar(&[("p/I.class", &iface), ("p/C.class", &sub_cls)]),
        )
        .unwrap();

        let queries = vec![
            "java.lang.NoSuchMethodError: p.I.clone()Ljava/lang/Object;".to_string(),
            "p.I#finalize()V".to_string(),
            "p.I#registerNatives()V".to_string(),
            "p.I#toString()Ljava/lang/String;".to_string(),
            "p.C#clone()Ljava/lang/Object;".to_string(),
        ];

        // With indexed `java/lang/Object.class`: interface rejects protected/static Object methods
        // while keeping public instance methods (`toString`) and class inheritance (`p.C#clone`).
        let with_rt = audit_classpath(&[app_jar.clone(), rt_jar], &queries).unwrap();
        assert_eq!(with_rt.resolutions[0].winner_has_member, Some(false));
        assert_eq!(with_rt.resolutions[1].winner_has_member, Some(false));
        assert_eq!(with_rt.resolutions[2].winner_has_member, Some(false));
        assert_eq!(with_rt.resolutions[3].winner_has_member, Some(true));
        assert_eq!(with_rt.resolutions[4].winner_has_member, Some(true));

        // Matches synthetic fallback when `Object.class` is not indexed.
        let without_rt = audit_classpath(&[app_jar], &queries).unwrap();
        assert_eq!(without_rt.resolutions[0].winner_has_member, Some(false));
        assert_eq!(without_rt.resolutions[1].winner_has_member, Some(false));
        assert_eq!(without_rt.resolutions[2].winner_has_member, Some(false));
        assert_eq!(without_rt.resolutions[3].winner_has_member, Some(true));
        assert_eq!(without_rt.resolutions[4].winner_has_member, Some(true));
    }

    #[test]
    fn ag_stat_10_multi_release_header_matches_jvm_whitespace_and_duplicate_semantics() {
        assert!(manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n"
        ));
        assert!(manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: TRUE\r\n"
        ));
        assert!(manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: True\r\n"
        ));
        assert!(manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release:\r\n  true\r\n"
        ));
        assert!(manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: tru\r\n e\r\n"
        ));
        assert!(manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: false\r\nMulti-Release: true\r\n"
        ));

        // OpenJDK `Attributes.read` + `Boolean.parseBoolean` rejects trailing/extra spaces,
        // missing `": "` separator, and last-occurrence override to false or `"true "`.
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: true \r\n"
        ));
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release:  true\r\n"
        ));
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release:true\r\n"
        ));
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release:\ttrue\r\n"
        ));
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: true\r\nMulti-Release: false\r\n"
        ));
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release: true\r\nMulti-Release: true \r\n"
        ));
        assert!(!manifest_declares_multi_release(
            b"Manifest-Version: 1.0\r\nMulti-Release:\r\n true\r\n"
        ));

        // End-to-end JAR audit confirms `Multi-Release: true ` does NOT resolve versioned entries.
        let dir = tempdir().unwrap();
        let foo_base = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "baseMethod",
                descriptor: "()V",
            }],
            false,
        );
        let foo_v17 = build_minimal_class(
            "com/acme/Foo",
            "java/lang/Object",
            &[],
            &[],
            &[MemberSpec {
                access_flags: 0x0001,
                name: "v17Method",
                descriptor: "()V",
            }],
            false,
        );
        let trailing_space_jar = dir.path().join("mr-trailing-space.jar");
        fs::write(
            &trailing_space_jar,
            build_stored_jar(&[
                ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\nMulti-Release: true \r\n"),
                ("com/acme/Foo.class", &foo_base),
                ("META-INF/versions/17/com/acme/Foo.class", &foo_v17),
            ]),
        )
        .unwrap();
        let rep = audit_classpath_with_release(
            &[trailing_space_jar],
            &["com.acme.Foo#v17Method()V".to_string()],
            false,
            Some(21),
        )
        .unwrap();
        assert_eq!(rep.resolutions[0].winner_has_member, Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn ah_stat_10_non_utf8_directory_resources_do_not_produce_false_duplicates() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root_key = ResourcePathKey::Utf8(String::new());
        let (k_80, d_80) = root_key.join_segment("", OsStr::from_bytes(b"res\x80.txt"));
        let (k_81, d_81) = root_key.join_segment("", OsStr::from_bytes(b"res\x81.txt"));
        let (k_fffd, d_fffd) = root_key.join_segment("", OsStr::new("res\u{FFFD}.txt"));

        assert_eq!(d_80, "res\u{FFFD}.txt");
        assert_eq!(d_81, "res\u{FFFD}.txt");
        assert_eq!(d_fffd, "res\u{FFFD}.txt");

        // Distinct non-UTF-8 keys in resource_index must NOT be grouped into a single duplicate.
        let mut resource_index: BTreeMap<ResourcePathKey, Vec<ScannedCopy>> = BTreeMap::new();
        for (idx, (key, disp, body)) in [
            (k_80.clone(), d_80.clone(), b"80".as_slice()),
            (k_81.clone(), d_81.clone(), b"81".as_slice()),
            (k_fffd.clone(), d_fffd.clone(), b"fffd".as_slice()),
        ]
        .into_iter()
        .enumerate()
        {
            resource_index.entry(key).or_default().push(ScannedCopy {
                resource_path: disp,
                classpath_index: idx,
                classpath_entry: format!("dir{idx}"),
                sha256: sha256_prefixed(body),
                bytes: body.to_vec(),
            });
        }
        assert!(
            duplicates_from_index(&resource_index).is_empty(),
            "distinct non-UTF-8 filenames must not collide into false duplicate"
        );

        // True duplicate (same raw bytes k_80 on another entry) IS reported, with lossy display string.
        resource_index.entry(k_80).or_default().push(ScannedCopy {
            resource_path: d_80,
            classpath_index: 99,
            classpath_entry: "dir_dup".to_string(),
            sha256: sha256_prefixed(b"80_v2"),
            bytes: b"80_v2".to_vec(),
        });
        let dups = duplicates_from_index(&resource_index);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].resource_path, "res\u{FFFD}.txt");
        assert!(dups[0].bytes_differ);

        // End-to-end directory classpath audit when filesystem accepts raw non-UTF-8 names (Linux).
        let dir = tempdir().unwrap();
        let d1 = dir.path().join("cp1");
        let d2 = dir.path().join("cp2");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        let f1 = d1.join(OsStr::from_bytes(b"cfg\x80.properties"));
        let f2 = d2.join(OsStr::from_bytes(b"cfg\x81.properties"));
        if fs::write(&f1, b"a=1\n").is_ok() && fs::write(&f2, b"a=2\n").is_ok() {
            let report = audit_classpath(&[d1, d2], &[]).unwrap();
            assert!(
                report.duplicates.is_empty(),
                "distinct non-UTF-8 files across classpath dirs must not report duplicate: {:?}",
                report.duplicates
            );
        }
    }
}