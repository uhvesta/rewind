use crate::artifact_diff::{crc32_ieee, inflate_raw, MAX_INFLATE_BYTES};
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_TARGET_JAVA_RELEASE: u16 = 25;
const CLASSFILE_MAGIC_BYTES: [u8; 4] = [0xCA, 0xFE, 0xBA, 0xBE];

const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedClass {
    pub internal_name: String,
    /// Resource-derived internal name expected from directory or archive path, or `None` for a
    /// standalone loose `.class` file whose identity comes solely from its own `this_class`.
    pub expected_internal_name: Option<String>,
    pub source_origin: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClasspathScanResult {
    pub classes: Vec<LoadedClass>,
    pub classpath_sha256: [u8; 32],
    pub jar_count: usize,
    pub dir_count: usize,
    pub skipped_multi_release: usize,
    pub skipped_invalid: usize,
    /// `.class` files (loose, in directories, or inside archives) whose bytes are not a
    /// readable class file. Missing / unsupported classpath entries are only counted in
    /// `skipped_invalid`; strict callers reject them up front with
    /// [`validate_classpath_entries`].
    pub invalid_classes: Vec<InvalidClassFile>,
    /// `true` when directory scanning encountered unreadable or cyclic symlinks.
    pub incomplete: bool,
    /// Diagnostic notes describing unreadable or cyclic symlinks skipped during directory scan.
    pub scan_notes: Vec<String>,
}

/// A class file that was found on the classpath but could not be read as a class.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InvalidClassFile {
    pub origin: String,
    pub reason: String,
}

const INVALID_HEADER_REASON: &str = "not a class file (bad magic or truncated header)";

/// Strict classpath validation for commands whose verdict depends on what was read
/// (`audit-bytecode`, `slice-crash`): every entry must exist and be a directory, a
/// `.class` file, or a `.jar`/`.zip` archive. Errors name the offending path.
pub fn validate_classpath_entries(entries: &[PathBuf]) -> Result<()> {
    if entries.is_empty() {
        bail!("no classpath entries given");
    }
    for path in entries {
        if !path.exists() {
            bail!("classpath entry '{}' does not exist", path.display());
        }
        if path.is_dir() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("class") | Some("jar") | Some("zip")) {
            bail!(
                "classpath entry '{}' is not a directory, a .class file, or a .jar/.zip archive",
                path.display()
            );
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct CdCandidate {
    raw_name: String,
    internal_name: String,
    version: u16,
    compression_method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

fn read_u16_le(data: &[u8], offset: usize) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| anyhow!("ZIP u16 offset overflow at {offset}"))?;
    let bytes: [u8; 2] = data
        .get(offset..end)
        .ok_or_else(|| anyhow!("truncated ZIP u16 at offset {offset}"))?
        .try_into()?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| anyhow!("ZIP u32 offset overflow at {offset}"))?;
    let bytes: [u8; 4] = data
        .get(offset..end)
        .ok_or_else(|| anyhow!("truncated ZIP u32 at offset {offset}"))?
        .try_into()?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(data: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| anyhow!("ZIP u64 offset overflow at {offset}"))?;
    let bytes: [u8; 8] = data
        .get(offset..end)
        .ok_or_else(|| anyhow!("truncated ZIP u64 at offset {offset}"))?
        .try_into()?;
    Ok(u64::from_le_bytes(bytes))
}

fn find_eocd_offset(data: &[u8]) -> Result<usize> {
    if data.len() < 22 {
        bail!("file too small to be a ZIP/JAR archive ({} bytes)", data.len());
    }
    let min_offset = data.len().saturating_sub(22 + 65_535);
    let mut pos = data.len() - 22;
    loop {
        if read_u32_le(data, pos)? == EOCD_SIG {
            let comment_len = read_u16_le(data, pos + 20)? as usize;
            if pos + 22 + comment_len == data.len() {
                return Ok(pos);
            }
        }
        if pos == min_offset {
            break;
        }
        pos -= 1;
    }
    bail!("ZIP End of Central Directory signature not found")
}

fn apply_zip64_extra(
    extra: &[u8],
    uncompressed_size: &mut u64,
    compressed_size: &mut u64,
    local_header_offset: &mut u64,
) {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let size = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        pos += 4;
        if pos + size > extra.len() {
            break;
        }
        if tag == 0x0001 {
            let field = &extra[pos..pos + size];
            let mut fpos = 0usize;
            if *uncompressed_size == u64::from(u32::MAX) && fpos + 8 <= field.len() {
                if let Ok(v) = read_u64_le(field, fpos) {
                    *uncompressed_size = v;
                }
                fpos += 8;
            }
            if *compressed_size == u64::from(u32::MAX) && fpos + 8 <= field.len() {
                if let Ok(v) = read_u64_le(field, fpos) {
                    *compressed_size = v;
                }
                fpos += 8;
            }
            if *local_header_offset == u64::from(u32::MAX) && fpos + 8 <= field.len() {
                if let Ok(v) = read_u64_le(field, fpos) {
                    *local_header_offset = v;
                }
            }
            break;
        }
        pos += size;
    }
}

fn classify_entry_path(raw_name: &str) -> Option<(u16, String)> {
    if raw_name.is_empty()
        || raw_name.starts_with('/')
        || raw_name.ends_with('/')
        || raw_name.contains('\\')
        || !raw_name.ends_with(".class")
    {
        return None;
    }

    let (version, rel_path) = if let Some(after) = raw_name.strip_prefix("META-INF/versions/") {
        let (ver_str, rest) = after.split_once('/')?;
        // JEP 238 version directories must use canonical decimal integers >= 9 without leading zeros.
        if ver_str.is_empty()
            || ver_str.starts_with('0')
            || !ver_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let ver = ver_str.parse::<u16>().ok()?;
        if ver < 9 || rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        (ver, rest)
    } else {
        (0u16, raw_name)
    };

    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if file_name == "module-info.class" || file_name == "package-info.class" {
        return None;
    }

    let internal_name = rel_path.strip_suffix(".class")?.to_string();
    if internal_name.is_empty() {
        return None;
    }

    Some((version, internal_name))
}

fn extract_zip_payload(jar_bytes: &[u8], cand: &CdCandidate) -> Result<Vec<u8>> {
    if cand.uncompressed_size > MAX_INFLATE_BYTES as u64 {
        bail!(
            "JAR entry '{}' uncompressed size {} exceeds {} byte limit",
            cand.raw_name,
            cand.uncompressed_size,
            MAX_INFLATE_BYTES
        );
    }

    let lfh_off = usize::try_from(cand.local_header_offset)
        .map_err(|_| anyhow!("local header offset overflow for '{}'", cand.raw_name))?;
    if lfh_off.checked_add(30).is_none_or(|end| end > jar_bytes.len())
        || read_u32_le(jar_bytes, lfh_off)? != LFH_SIG
    {
        bail!(
            "invalid ZIP local file header for '{}' at {lfh_off}",
            cand.raw_name
        );
    }

    let lfh_name_len = read_u16_le(jar_bytes, lfh_off + 26)? as usize;
    let lfh_extra_len = read_u16_le(jar_bytes, lfh_off + 28)? as usize;
    let payload_start = lfh_off
        .checked_add(30 + lfh_name_len + lfh_extra_len)
        .ok_or_else(|| anyhow!("ZIP local header length overflow for '{}'", cand.raw_name))?;
    let comp_len = usize::try_from(cand.compressed_size)
        .map_err(|_| anyhow!("compressed size overflow for '{}'", cand.raw_name))?;
    let payload_end = payload_start
        .checked_add(comp_len)
        .ok_or_else(|| anyhow!("ZIP payload end overflow for '{}'", cand.raw_name))?;
    if payload_end > jar_bytes.len() {
        bail!("ZIP entry payload out of bounds for '{}'", cand.raw_name);
    }

    let payload = &jar_bytes[payload_start..payload_end];
    match cand.compression_method {
        0 => {
            if payload.len() as u64 != cand.uncompressed_size {
                bail!(
                    "stored JAR entry '{}' size mismatch: payload={} header={}",
                    cand.raw_name,
                    payload.len(),
                    cand.uncompressed_size
                );
            }
            let actual_crc = crc32_ieee(payload);
            if actual_crc != cand.crc32 {
                bail!(
                    "stored JAR entry '{}' CRC-32 mismatch: computed={actual_crc:#010x} header={:#010x}",
                    cand.raw_name,
                    cand.crc32
                );
            }
            Ok(payload.to_vec())
        }
        8 => {
            let inflated = inflate_raw(payload)
                .with_context(|| format!("failed to inflate JAR entry '{}'", cand.raw_name))?;
            if inflated.len() as u64 != cand.uncompressed_size {
                bail!(
                    "deflated JAR entry '{}' size mismatch: inflated={} header={}",
                    cand.raw_name,
                    inflated.len(),
                    cand.uncompressed_size
                );
            }
            let actual_crc = crc32_ieee(&inflated);
            if actual_crc != cand.crc32 {
                bail!(
                    "deflated JAR entry '{}' CRC-32 mismatch: computed={actual_crc:#010x} header={:#010x}",
                    cand.raw_name,
                    cand.crc32
                );
            }
            Ok(inflated)
        }
        method => {
            bail!(
                "unsupported ZIP compression method {method} for JAR entry '{}'",
                cand.raw_name
            );
        }
    }
}

fn extract_zip_entry(jar_bytes: &[u8], source_label: &str, cand: &CdCandidate) -> Result<LoadedClass> {
    let bytes = extract_zip_payload(jar_bytes, cand)?;
    Ok(LoadedClass {
        internal_name: cand.internal_name.clone(),
        expected_internal_name: Some(cand.internal_name.clone()),
        source_origin: format!("{source_label}!/{}", cand.raw_name),
        bytes,
    })
}

fn is_manifest_path(raw_name: &str) -> bool {
    raw_name.eq_ignore_ascii_case("META-INF/MANIFEST.MF")
}

struct Zip64EocdFields {
    total_entries: u64,
    cd_size: u64,
    cd_offset: u64,
}

/// Validates and reads a ZIP64 End of Central Directory record referenced by a locator
/// immediately preceding `eocd_off`. Returns `None` if no EOCD sentinel is present or
/// if the locator / target record is incomplete or inconsistent (so coincidental
/// `PK\x06\x07` bytes inside an ordinary ZIP entry comment are safely ignored).
fn try_read_zip64_eocd(
    jar_bytes: &[u8],
    eocd_off: usize,
    eocd_total_entries: u16,
    eocd_cd_size: u32,
    eocd_cd_offset: u32,
) -> Option<Zip64EocdFields> {
    let eocd_disk = read_u16_le(jar_bytes, eocd_off + 4).ok()?;
    let eocd_cd_disk = read_u16_le(jar_bytes, eocd_off + 6).ok()?;
    let eocd_disk_entries = read_u16_le(jar_bytes, eocd_off + 8).ok()?;
    let has_sentinel = eocd_disk == u16::MAX
        || eocd_cd_disk == u16::MAX
        || eocd_disk_entries == u16::MAX
        || eocd_total_entries == u16::MAX
        || eocd_cd_size == u32::MAX
        || eocd_cd_offset == u32::MAX;
    if !has_sentinel || eocd_off < 20 {
        return None;
    }

    let loc_off = eocd_off - 20;
    if read_u32_le(jar_bytes, loc_off).ok()? != ZIP64_EOCD_LOCATOR_SIG {
        return None;
    }
    let loc_disk = read_u32_le(jar_bytes, loc_off + 4).ok()?;
    let z64_off = usize::try_from(read_u64_le(jar_bytes, loc_off + 8).ok()?).ok()?;
    let total_disks = read_u32_le(jar_bytes, loc_off + 16).ok()?;

    // Complete 56-byte ZIP64 EOCD fixed header must fit before the locator without overflow.
    let z64_min_end = z64_off.checked_add(56)?;
    if z64_min_end > loc_off || read_u32_le(jar_bytes, z64_off).ok()? != ZIP64_EOCD_SIG {
        return None;
    }

    // Remaining record size (starting at offset +12) must be >= 44 and fit before the locator.
    let body_size_u64 = read_u64_le(jar_bytes, z64_off + 4).ok()?;
    if body_size_u64 < 44 {
        return None;
    }
    let body_size = usize::try_from(body_size_u64).ok()?;
    let z64_end = z64_off.checked_add(12)?.checked_add(body_size)?;
    if z64_end > loc_off {
        return None;
    }

    let z64_disk = read_u32_le(jar_bytes, z64_off + 16).ok()?;
    let z64_cd_disk = read_u32_le(jar_bytes, z64_off + 20).ok()?;
    let z64_disk_entries = read_u64_le(jar_bytes, z64_off + 24).ok()?;
    let z64_total_entries = read_u64_le(jar_bytes, z64_off + 32).ok()?;
    let z64_cd_size = read_u64_le(jar_bytes, z64_off + 40).ok()?;
    let z64_cd_offset = read_u64_le(jar_bytes, z64_off + 48).ok()?;

    if z64_disk != 0 || z64_cd_disk != 0 || loc_disk != 0 || total_disks > 1 {
        return None;
    }
    if eocd_disk_entries != u16::MAX && z64_disk_entries != u64::from(eocd_disk_entries) {
        return None;
    }
    if eocd_total_entries != u16::MAX && z64_total_entries != u64::from(eocd_total_entries) {
        return None;
    }
    if eocd_cd_size != u32::MAX && z64_cd_size != u64::from(eocd_cd_size) {
        return None;
    }
    if eocd_cd_offset != u32::MAX && z64_cd_offset != u64::from(eocd_cd_offset) {
        return None;
    }

    let cd_start = usize::try_from(z64_cd_offset).ok()?;
    let cd_len = usize::try_from(z64_cd_size).ok()?;
    let cd_end = cd_start.checked_add(cd_len)?;
    if cd_end > z64_off {
        return None;
    }

    Some(Zip64EocdFields {
        total_entries: z64_total_entries,
        cd_size: z64_cd_size,
        cd_offset: z64_cd_offset,
    })
}

pub fn scan_jar_class_entries(
    jar_bytes: &[u8],
    source_label: &str,
    target_java_release: Option<u16>,
) -> Result<(Vec<LoadedClass>, usize)> {
    let target_release = target_java_release.unwrap_or(DEFAULT_TARGET_JAVA_RELEASE);
    let eocd_off = find_eocd_offset(jar_bytes)?;

    let eocd_total_entries = read_u16_le(jar_bytes, eocd_off + 10)?;
    let eocd_cd_size = read_u32_le(jar_bytes, eocd_off + 12)?;
    let eocd_cd_offset = read_u32_le(jar_bytes, eocd_off + 16)?;

    let mut total_entries = u64::from(eocd_total_entries);
    let mut cd_size = u64::from(eocd_cd_size);
    let mut cd_offset = u64::from(eocd_cd_offset);

    if let Some(z64) = try_read_zip64_eocd(
        jar_bytes,
        eocd_off,
        eocd_total_entries,
        eocd_cd_size,
        eocd_cd_offset,
    ) {
        if eocd_total_entries == u16::MAX {
            total_entries = z64.total_entries;
        }
        if eocd_cd_size == u32::MAX {
            cd_size = z64.cd_size;
        }
        if eocd_cd_offset == u32::MAX {
            cd_offset = z64.cd_offset;
        }
    }

    let cd_start =
        usize::try_from(cd_offset).map_err(|_| anyhow!("ZIP central directory offset overflow"))?;
    let cd_len =
        usize::try_from(cd_size).map_err(|_| anyhow!("ZIP central directory size overflow"))?;
    let cd_end = cd_start
        .checked_add(cd_len)
        .ok_or_else(|| anyhow!("ZIP central directory end overflow"))?;
    if cd_end > jar_bytes.len() {
        bail!(
            "ZIP central directory out of bounds ({cd_start}..{cd_end} > {})",
            jar_bytes.len()
        );
    }

    let _ = total_entries;
    let mut manifest_cand: Option<CdCandidate> = None;
    let mut class_candidates: Vec<CdCandidate> = Vec::new();
    let mut pos = cd_start;

    while pos < cd_end {
        if pos + 46 > cd_end {
            bail!("truncated ZIP central directory header at {pos}");
        }
        if read_u32_le(jar_bytes, pos)? != CD_SIG {
            bail!("invalid ZIP central directory signature at {pos}");
        }

        let compression_method = read_u16_le(jar_bytes, pos + 10)?;
        let crc32 = read_u32_le(jar_bytes, pos + 16)?;
        let mut compressed_size = u64::from(read_u32_le(jar_bytes, pos + 20)?);
        let mut uncompressed_size = u64::from(read_u32_le(jar_bytes, pos + 24)?);
        let name_len = read_u16_le(jar_bytes, pos + 28)? as usize;
        let extra_len = read_u16_le(jar_bytes, pos + 30)? as usize;
        let comment_len = read_u16_le(jar_bytes, pos + 32)? as usize;
        let mut local_header_offset = u64::from(read_u32_le(jar_bytes, pos + 42)?);

        let name_start = pos + 46;
        let extra_start = name_start + name_len;
        let comment_start = extra_start + extra_len;
        let next_pos = comment_start + comment_len;
        if next_pos > cd_end {
            bail!("truncated ZIP central directory entry at {pos}");
        }

        let raw_name = String::from_utf8_lossy(&jar_bytes[name_start..extra_start]).into_owned();
        let extra_field = &jar_bytes[extra_start..comment_start];
        apply_zip64_extra(
            extra_field,
            &mut uncompressed_size,
            &mut compressed_size,
            &mut local_header_offset,
        );

        pos = next_pos;

        if is_manifest_path(&raw_name) {
            manifest_cand = Some(CdCandidate {
                raw_name,
                internal_name: String::new(),
                version: 0,
                compression_method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
            continue;
        }

        let Some((version, internal_name)) = classify_entry_path(&raw_name) else {
            continue;
        };

        class_candidates.push(CdCandidate {
            raw_name,
            internal_name,
            version,
            compression_method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
    }

    let is_multi_release = if let Some(mf) = manifest_cand.as_ref() {
        let mf_bytes = extract_zip_payload(jar_bytes, mf)?;
        crate::classpath_audit::manifest_declares_multi_release(&mf_bytes)
    } else {
        false
    };

    let mut selected: BTreeMap<String, CdCandidate> = BTreeMap::new();
    let mut skipped_multi_release = 0usize;
    for candidate in class_candidates {
        if !is_multi_release && candidate.version > 0 {
            skipped_multi_release += 1;
            continue;
        }
        if candidate.version > target_release {
            skipped_multi_release += 1;
            continue;
        }

        let key = candidate.internal_name.clone();
        match selected.get(&key) {
            Some(existing) if candidate.version > existing.version => {
                selected.insert(key, candidate);
                skipped_multi_release += 1;
            }
            Some(existing) if candidate.version == existing.version => {
                selected.insert(key, candidate);
            }
            Some(_) => {
                skipped_multi_release += 1;
            }
            None => {
                selected.insert(key, candidate);
            }
        }
    }

    let candidates: Vec<CdCandidate> = selected.into_values().collect();
    let classes: Vec<LoadedClass> = candidates
        .par_iter()
        .map(|cand| extract_zip_entry(jar_bytes, source_label, cand))
        .collect::<Result<Vec<_>>>()?;

    Ok((classes, skipped_multi_release))
}

struct EntryScanOutput {
    classes: Vec<(ResourcePathKey, LoadedClass)>,
    jar_count: usize,
    dir_count: usize,
    skipped_multi_release: usize,
    skipped_invalid: usize,
    invalid_classes: Vec<InvalidClassFile>,
    incomplete: bool,
    scan_notes: Vec<String>,
}

/// Lossless identity key for a walked directory entry or archive resource path.
///
/// Valid UTF-8 paths normalize to `Utf8(posix_rel)` so directory entries and JAR
/// entries share canonical keys across platforms; paths with non-UTF-8 OS segments
/// preserve raw OS bytes in `RawRelPath` so distinct byte sequences never collide
/// under lossy `U+FFFD` replacement.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum ResourcePathKey {
    Utf8(String),
    RawRelPath(PathBuf),
}

impl ResourcePathKey {
    pub(crate) fn join_segment(&self, display_prefix: &str, seg: &std::ffi::OsStr) -> (Self, String) {
        let lossy = seg.to_string_lossy();
        let child_display = if display_prefix.is_empty() {
            lossy.into_owned()
        } else {
            format!("{display_prefix}/{lossy}")
        };
        let child_key = match (self, seg.to_str()) {
            (Self::Utf8(_), Some(_)) => Self::Utf8(child_display.clone()),
            (Self::Utf8(prefix), None) => {
                let mut p = PathBuf::new();
                if !prefix.is_empty() {
                    for part in prefix.split('/') {
                        p.push(part);
                    }
                }
                p.push(seg);
                Self::RawRelPath(p)
            }
            (Self::RawRelPath(prefix), _) => Self::RawRelPath(prefix.join(seg)),
        };
        (child_key, child_display)
    }

    pub(crate) fn to_display_string(&self) -> String {
        match self {
            Self::Utf8(s) => s.clone(),
            Self::RawRelPath(p) => {
                let mut parts = Vec::new();
                for comp in p.components() {
                    parts.push(comp.as_os_str().to_string_lossy().into_owned());
                }
                parts.join("/")
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WalkedDirFile {
    pub(crate) key: ResourcePathKey,
    pub(crate) rel_display: String,
    pub(crate) full_path: PathBuf,
}

fn is_valid_classfile_header(bytes: &[u8]) -> bool {
    bytes.len() >= 10 && bytes[0..4] == CLASSFILE_MAGIC_BYTES
}

fn decode_mutf8_lossless_or_lossy(raw: &[u8]) -> std::borrow::Cow<'_, str> {
    if let Ok(s) = std::str::from_utf8(raw) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b0 = raw[i];
        if b0 < 0x80 {
            out.push(b0 as char);
            i += 1;
        } else if (b0 & 0xE0) == 0xC0 {
            if i + 1 < raw.len() {
                let b1 = raw[i + 1];
                if (b1 & 0xC0) == 0x80 {
                    let cp = ((u32::from(b0 & 0x1F)) << 6) | u32::from(b1 & 0x3F);
                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                    i += 2;
                    continue;
                }
            }
            out.push('\u{FFFD}');
            i += 1;
        } else if (b0 & 0xF0) == 0xE0 {
            if i + 2 < raw.len() {
                let b1 = raw[i + 1];
                let b2 = raw[i + 2];
                if (b1 & 0xC0) == 0x80 && (b2 & 0xC0) == 0x80 {
                    let unit = ((u32::from(b0 & 0x0F)) << 12)
                        | ((u32::from(b1 & 0x3F)) << 6)
                        | u32::from(b2 & 0x3F);
                    if (0xD800..=0xDBFF).contains(&unit) && i + 5 < raw.len() {
                        let b3 = raw[i + 3];
                        let b4 = raw[i + 4];
                        let b5 = raw[i + 5];
                        if (b3 & 0xF0) == 0xE0 && (b4 & 0xC0) == 0x80 && (b5 & 0xC0) == 0x80 {
                            let low = ((u32::from(b3 & 0x0F)) << 12)
                                | ((u32::from(b4 & 0x3F)) << 6)
                                | u32::from(b5 & 0x3F);
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let cp = 0x1_0000 + (((unit - 0xD800) << 10) | (low - 0xDC00));
                                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                i += 6;
                                continue;
                            }
                        }
                    }
                    out.push(char::from_u32(unit).unwrap_or('\u{FFFD}'));
                    i += 3;
                    continue;
                }
            }
            out.push('\u{FFFD}');
            i += 1;
        } else {
            out.push('\u{FFFD}');
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Extracts `this_class` internal name from raw classfile bytes by decoding only the header and
/// constant pool (accepting any major version with valid JVMS constant-pool layout).
fn read_class_this_name(bytes: &[u8]) -> Result<String> {
    if !is_valid_classfile_header(bytes) {
        bail!("{INVALID_HEADER_REASON}");
    }
    let read_u16 = |pos: usize| -> Result<u16> {
        let b: [u8; 2] = bytes
            .get(pos..pos + 2)
            .ok_or_else(|| anyhow!("truncated class file at offset {pos}"))?
            .try_into()?;
        Ok(u16::from_be_bytes(b))
    };

    let cp_count = read_u16(8)? as usize;
    if cp_count == 0 {
        bail!("invalid constant_pool_count 0");
    }
    let mut utf8_slices: Vec<Option<(usize, usize)>> = vec![None; cp_count];
    let mut class_name_idxs: Vec<Option<u16>> = vec![None; cp_count];

    let mut pos = 10usize;
    let mut idx = 1usize;
    while idx < cp_count {
        let tag = *bytes
            .get(pos)
            .ok_or_else(|| anyhow!("truncated constant pool at index {idx}"))?;
        pos += 1;
        match tag {
            1 => {
                let len = read_u16(pos)? as usize;
                pos += 2;
                let end = pos
                    .checked_add(len)
                    .ok_or_else(|| anyhow!("constant pool Utf8 length overflow"))?;
                if end > bytes.len() {
                    bail!("truncated constant pool Utf8 entry at index {idx}");
                }
                utf8_slices[idx] = Some((pos, len));
                pos = end;
                idx += 1;
            }
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                if pos.checked_add(4).is_none_or(|e| e > bytes.len()) {
                    bail!("truncated constant pool entry at index {idx}");
                }
                pos += 4;
                idx += 1;
            }
            5 | 6 => {
                if pos.checked_add(8).is_none_or(|e| e > bytes.len()) {
                    bail!("truncated constant pool Long/Double entry at index {idx}");
                }
                pos += 8;
                idx += 1;
                if idx >= cp_count {
                    bail!(
                        "Long/Double at constant pool index {} overflows constant_pool_count {cp_count}",
                        idx - 1
                    );
                }
                idx += 1;
            }
            7 => {
                let name_idx = read_u16(pos)?;
                pos += 2;
                class_name_idxs[idx] = Some(name_idx);
                idx += 1;
            }
            8 | 16 | 19 | 20 => {
                if pos.checked_add(2).is_none_or(|e| e > bytes.len()) {
                    bail!("truncated constant pool entry at index {idx}");
                }
                pos += 2;
                idx += 1;
            }
            15 => {
                if pos.checked_add(3).is_none_or(|e| e > bytes.len()) {
                    bail!("truncated constant pool MethodHandle entry at index {idx}");
                }
                pos += 3;
                idx += 1;
            }
            _ => bail!("unknown constant pool tag {tag} at index {idx}"),
        }
    }

    // access_flags (2 bytes) + this_class (2 bytes)
    let _access_flags = read_u16(pos)?;
    let this_class_idx = read_u16(pos + 2)? as usize;
    let name_idx = class_name_idxs
        .get(this_class_idx)
        .and_then(|v| *v)
        .ok_or_else(|| anyhow!("invalid this_class constant pool index {this_class_idx}"))?
        as usize;
    let (u_off, u_len) = utf8_slices
        .get(name_idx)
        .and_then(|v| *v)
        .ok_or_else(|| anyhow!("invalid class name Utf8 constant pool index {name_idx}"))?;
    Ok(decode_mutf8_lossless_or_lossy(&bytes[u_off..u_off + u_len]).into_owned())
}

/// Shared directory `.class` eligibility predicate: requires exact lowercase `.class` suffix,
/// excludes `module-info.class` and `package-info.class`, and returns the resource-derived
/// internal class name.
pub(crate) fn dir_class_internal_name(rel: &str) -> Option<&str> {
    let internal_name = rel.strip_suffix(".class")?;
    let file_name = rel.rsplit('/').next().unwrap_or(rel);
    if file_name == "module-info.class" || file_name == "package-info.class" {
        return None;
    }
    if internal_name.is_empty() || internal_name.ends_with('/') {
        return None;
    }
    Some(internal_name)
}

pub(crate) fn dir_class_identity(
    key: &ResourcePathKey,
    rel_display: &str,
) -> Option<(ResourcePathKey, String)> {
    let internal_display = dir_class_internal_name(rel_display)?.to_string();
    let class_key = match key {
        ResourcePathKey::Utf8(_) => ResourcePathKey::Utf8(internal_display.clone()),
        ResourcePathKey::RawRelPath(rel_path) => {
            let file_name = rel_path.file_name()?;
            #[cfg(unix)]
            let stripped_name: std::ffi::OsString = {
                use std::os::unix::ffi::OsStrExt;
                let stem = file_name.as_bytes().strip_suffix(b".class")?;
                std::ffi::OsStr::from_bytes(stem).to_os_string()
            };
            #[cfg(not(unix))]
            let stripped_name: std::ffi::OsString = rel_path.file_stem()?.to_os_string();
            ResourcePathKey::RawRelPath(rel_path.with_file_name(stripped_name))
        }
    };
    Some((class_key, internal_display))
}

/// Traverse `dir_path` following symlinked package directories while preventing cycles via
/// canonical ancestor tracking.
///
/// Returns `(sorted WalkedDirFile entries with lossless identity keys, scan_notes)`. Fails only
/// when `dir_path` itself cannot be canonicalized or read; unreadable/broken/cyclic symlinks and
/// unreadable subdirectories inside the tree are skipped and recorded in `scan_notes`.
pub(crate) fn collect_directory_files_with_symlinks(
    dir_path: &Path,
) -> Result<(Vec<WalkedDirFile>, Vec<String>)> {
    fn visit_dir(
        logical_dir: &Path,
        rel_key_prefix: &ResourcePathKey,
        rel_display_prefix: &str,
        is_root: bool,
        ancestors: &mut BTreeSet<PathBuf>,
        files: &mut Vec<WalkedDirFile>,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        let entries_res = fs::read_dir(logical_dir);
        let read_dir = match entries_res {
            Ok(rd) => rd,
            Err(e) if is_root => {
                return Err(e).with_context(|| {
                    format!("walking directory '{}'", logical_dir.display())
                });
            }
            Err(e) => {
                notes.push(format!(
                    "unreadable directory '{}': {e}",
                    logical_dir.display()
                ));
                return Ok(());
            }
        };

        let mut dir_entries = Vec::new();
        for item in read_dir {
            match item {
                Ok(entry) => dir_entries.push(entry),
                Err(e) => {
                    notes.push(format!(
                        "failed reading directory entry in '{}': {e}",
                        logical_dir.display()
                    ));
                }
            }
        }
        dir_entries.sort_by_key(|a| a.file_name());

        for entry in dir_entries {
            let child_path = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) => {
                    notes.push(format!(
                        "unreadable entry '{}': {e}",
                        child_path.display()
                    ));
                    continue;
                }
            };
            let raw_name = entry.file_name();
            if raw_name.is_empty() {
                continue;
            }
            let (child_key, child_display) =
                rel_key_prefix.join_segment(rel_display_prefix, &raw_name);

            if ft.is_file() {
                files.push(WalkedDirFile {
                    key: child_key,
                    rel_display: child_display,
                    full_path: child_path,
                });
            } else if ft.is_dir() {
                match fs::canonicalize(&child_path) {
                    Ok(canon) => {
                        if ancestors.insert(canon.clone()) {
                            visit_dir(
                                &child_path,
                                &child_key,
                                &child_display,
                                false,
                                ancestors,
                                files,
                                notes,
                            )?;
                            ancestors.remove(&canon);
                        } else {
                            notes.push(format!(
                                "cyclic directory '{}' -> '{}' skipped",
                                child_path.display(),
                                canon.display()
                            ));
                        }
                    }
                    Err(e) => {
                        notes.push(format!(
                            "unreadable directory '{}': {e}",
                            child_path.display()
                        ));
                    }
                }
            } else if ft.is_symlink() {
                match fs::metadata(&child_path) {
                    Ok(meta) if meta.is_file() => {
                        files.push(WalkedDirFile {
                            key: child_key,
                            rel_display: child_display,
                            full_path: child_path,
                        });
                    }
                    Ok(meta) if meta.is_dir() => match fs::canonicalize(&child_path) {
                        Ok(canon) => {
                            if ancestors.insert(canon.clone()) {
                                visit_dir(
                                    &child_path,
                                    &child_key,
                                    &child_display,
                                    false,
                                    ancestors,
                                    files,
                                    notes,
                                )?;
                                ancestors.remove(&canon);
                            } else {
                                notes.push(format!(
                                    "cyclic symlink directory '{}' -> '{}' skipped",
                                    child_path.display(),
                                    canon.display()
                                ));
                            }
                        }
                        Err(e) => {
                            notes.push(format!(
                                "unreadable symlink directory '{}': {e}",
                                child_path.display()
                            ));
                        }
                    },
                    Ok(_) => {}
                    Err(e) => {
                        notes.push(format!(
                            "unreadable or cyclic symlink '{}': {e}",
                            child_path.display()
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    let canon_root = fs::canonicalize(dir_path)
        .with_context(|| format!("canonicalizing directory '{}'", dir_path.display()))?;
    let mut ancestors = BTreeSet::new();
    ancestors.insert(canon_root);
    let mut files = Vec::new();
    let mut notes = Vec::new();
    let root_key = ResourcePathKey::Utf8(String::new());
    visit_dir(dir_path, &root_key, "", true, &mut ancestors, &mut files, &mut notes)?;
    files.sort_by(|a, b| a.key.cmp(&b.key));
    Ok((files, notes))
}

fn scan_directory_classes(dir_path: &Path) -> Result<EntryScanOutput> {
    let (all_files, scan_notes) = collect_directory_files_with_symlinks(dir_path)?;
    let mut class_files = Vec::new();
    for walked in all_files {
        let Some((class_key, internal_display)) =
            dir_class_identity(&walked.key, &walked.rel_display)
        else {
            continue;
        };
        class_files.push((class_key, internal_display, walked.full_path));
    }

    class_files.sort_by(|a, b| a.0.cmp(&b.0));

    let classes: Vec<(ResourcePathKey, LoadedClass)> = class_files
        .par_iter()
        .map(|(class_key, internal_name, file_path)| {
            let bytes = fs::read(file_path)
                .with_context(|| format!("reading class file '{}'", file_path.display()))?;
            let source_origin = file_path.to_string_lossy().into_owned();
            Ok((
                class_key.clone(),
                LoadedClass {
                    internal_name: internal_name.clone(),
                    expected_internal_name: Some(internal_name.clone()),
                    source_origin,
                    bytes,
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(EntryScanOutput {
        classes,
        jar_count: 0,
        dir_count: 1,
        skipped_multi_release: 0,
        skipped_invalid: 0,
        incomplete: !scan_notes.is_empty(),
        invalid_classes: Vec::new(),
        scan_notes,
    })
}

/// A single `.class` file given directly as a classpath entry: its internal name comes
/// from the class's own `this_class`, since there is no package root to strip.
fn scan_loose_class_file(path: &Path) -> Result<EntryScanOutput> {
    let bytes =
        fs::read(path).with_context(|| format!("reading class file '{}'", path.display()))?;
    let source_origin = path.to_string_lossy().into_owned();
    let parsed = if is_valid_classfile_header(&bytes) {
        super::parser::parse_class(&bytes)
            .map(|cv| cv.this_class.into_owned())
            .map_err(|e| format!("{e:#}"))
    } else {
        Err(INVALID_HEADER_REASON.to_string())
    };
    let mut out = EntryScanOutput {
        classes: Vec::new(),
        jar_count: 0,
        dir_count: 0,
        skipped_multi_release: 0,
        skipped_invalid: 0,
        invalid_classes: Vec::new(),
        incomplete: false,
        scan_notes: Vec::new(),
    };
    match parsed {
        Ok(internal_name) => {
            let key = ResourcePathKey::Utf8(internal_name.clone());
            out.classes.push((
                key,
                LoadedClass {
                    internal_name,
                    expected_internal_name: None,
                    source_origin,
                    bytes,
                },
            ));
        }
        Err(reason) => {
            out.skipped_invalid = 1;
            out.incomplete = true;
            out.invalid_classes.push(InvalidClassFile {
                origin: source_origin,
                reason,
            });
        }
    }
    Ok(out)
}

fn scan_single_classpath_entry(
    path: &Path,
    target_java_release: Option<u16>,
) -> Result<EntryScanOutput> {
    if !path.exists() {
        return Ok(EntryScanOutput {
            classes: Vec::new(),
            jar_count: 0,
            dir_count: 0,
            skipped_multi_release: 0,
            skipped_invalid: 1,
            invalid_classes: Vec::new(),
            incomplete: true,
            scan_notes: vec![format!("classpath entry '{}' does not exist", path.display())],
        });
    }

    if path.is_dir() {
        return scan_directory_classes(path);
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if ext.as_deref() == Some("class") {
        return scan_loose_class_file(path);
    }
    if !matches!(ext.as_deref(), Some("jar") | Some("zip")) {
        return Ok(EntryScanOutput {
            classes: Vec::new(),
            jar_count: 0,
            dir_count: 0,
            skipped_multi_release: 0,
            skipped_invalid: 1,
            invalid_classes: Vec::new(),
            incomplete: true,
            scan_notes: vec![format!("unsupported classpath entry '{}'", path.display())],
        });
    }

    let jar_bytes =
        fs::read(path).with_context(|| format!("reading JAR '{}'", path.display()))?;
    let label = path.to_string_lossy();
    let (raw_classes, skipped_multi_release) =
        match scan_jar_class_entries(&jar_bytes, &label, target_java_release) {
            Ok(res) => res,
            Err(e) => {
                return Ok(EntryScanOutput {
                    classes: Vec::new(),
                    jar_count: 0,
                    dir_count: 0,
                    skipped_multi_release: 0,
                    skipped_invalid: 1,
                    invalid_classes: vec![InvalidClassFile {
                        origin: label.into_owned(),
                        reason: format!("{e:#}"),
                    }],
                    incomplete: true,
                    scan_notes: Vec::new(),
                });
            }
        };

    let classes = raw_classes
        .into_iter()
        .map(|cls| (ResourcePathKey::Utf8(cls.internal_name.clone()), cls))
        .collect();
    Ok(EntryScanOutput {
        classes,
        jar_count: 1,
        dir_count: 0,
        skipped_multi_release,
        skipped_invalid: 0,
        incomplete: false,
        invalid_classes: Vec::new(),
        scan_notes: Vec::new(),
    })
}

pub fn scan_classpath(entries: &[PathBuf]) -> Result<ClasspathScanResult> {
    scan_classpath_with_release(entries, None)
}

pub fn scan_classpath_with_release(
    entries: &[PathBuf],
    target_java_release: Option<u16>,
) -> Result<ClasspathScanResult> {
    let per_entry: Vec<EntryScanOutput> = entries
        .par_iter()
        .map(|path| scan_single_classpath_entry(path, target_java_release))
        .collect::<Result<Vec<_>>>()?;

    let mut seen: HashSet<ResourcePathKey> = HashSet::new();
    let mut accepted: Vec<(ResourcePathKey, LoadedClass)> = Vec::new();
    let mut jar_count = 0usize;
    let mut dir_count = 0usize;
    let mut skipped_multi_release = 0usize;
    let mut skipped_invalid = 0usize;
    let mut invalid_classes = Vec::new();
    let mut incomplete = false;
    let mut scan_notes = Vec::new();

    for output in per_entry {
        jar_count += output.jar_count;
        dir_count += output.dir_count;
        skipped_multi_release += output.skipped_multi_release;
        skipped_invalid += output.skipped_invalid;
        invalid_classes.extend(output.invalid_classes);
        incomplete |= output.incomplete;
        scan_notes.extend(output.scan_notes);
        for (class_key, cls) in output.classes {
            if let Some(expected) = cls.expected_internal_name.as_deref() {
                if !seen.insert(class_key.clone()) {
                    continue;
                }
                if !is_valid_classfile_header(&cls.bytes) {
                    skipped_invalid += 1;
                    invalid_classes.push(InvalidClassFile {
                        origin: cls.source_origin,
                        reason: INVALID_HEADER_REASON.to_string(),
                    });
                    incomplete = true;
                    continue;
                }
                match read_class_this_name(&cls.bytes) {
                    Ok(actual) if actual == expected => accepted.push((class_key, cls)),
                    Ok(actual) => {
                        skipped_invalid += 1;
                        invalid_classes.push(InvalidClassFile {
                            origin: cls.source_origin,
                            reason: format!(
                                "class file this_class '{actual}' does not match classpath resource name '{expected}'"
                            ),
                        });
                        incomplete = true;
                    }
                    Err(err) => {
                        skipped_invalid += 1;
                        invalid_classes.push(InvalidClassFile {
                            origin: cls.source_origin,
                            reason: format!("{err:#}"),
                        });
                        incomplete = true;
                    }
                }
            } else if seen.insert(class_key.clone()) {
                accepted.push((class_key, cls));
            }
        }
    }
    incomplete |= !invalid_classes.is_empty();

    accepted.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    for (class_key, cls) in &accepted {
        match class_key {
            ResourcePathKey::Utf8(name) => {
                hasher.update((name.len() as u64).to_le_bytes());
                hasher.update(name.as_bytes());
            }
            ResourcePathKey::RawRelPath(rel) => {
                let raw = rel.as_os_str().as_encoded_bytes();
                hasher.update((raw.len() as u64).to_le_bytes());
                hasher.update(raw);
            }
        }
        hasher.update((cls.bytes.len() as u64).to_le_bytes());
        hasher.update(&cls.bytes);
    }
    let classes: Vec<LoadedClass> = accepted.into_iter().map(|(_, cls)| cls).collect();
    let classpath_sha256: [u8; 32] = hasher.finalize().into();

    Ok(ClasspathScanResult {
        classes,
        classpath_sha256,
        jar_count,
        dir_count,
        skipped_multi_release,
        skipped_invalid,
        invalid_classes,
        incomplete,
        scan_notes,
    })
}

pub fn compute_classpath_fingerprint(entries: &[PathBuf]) -> Result<[u8; 32]> {
    Ok(scan_classpath(entries)?.classpath_sha256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classfile::parser::test_builder::ClassBuilder;
    use tempfile::TempDir;

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        bit_cnt: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                bit_cnt: 0,
            }
        }

        fn push_bits_lsb(&mut self, val: u32, n: u8) {
            for i in 0..n {
                let bit = ((val >> i) & 1) as u8;
                self.cur |= bit << self.bit_cnt;
                self.bit_cnt += 1;
                if self.bit_cnt == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.bit_cnt = 0;
                }
            }
        }

        fn push_bits_msb(&mut self, val: u32, n: u8) {
            for i in (0..n).rev() {
                let bit = ((val >> i) & 1) as u8;
                self.cur |= bit << self.bit_cnt;
                self.bit_cnt += 1;
                if self.bit_cnt == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.bit_cnt = 0;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.bit_cnt > 0 {
                self.bytes.push(self.cur);
            }
            self.bytes
        }
    }

    fn deflate_fixed_literals(data: &[u8]) -> Vec<u8> {
        let mut bw = BitWriter::new();
        // BFINAL = 1, BTYPE = 01 (fixed Huffman)
        bw.push_bits_lsb(1, 1);
        bw.push_bits_lsb(1, 2);
        for &b in data {
            if b <= 143 {
                bw.push_bits_msb(0x30 + u32::from(b), 8);
            } else {
                bw.push_bits_msb(0x190 + u32::from(b - 144), 9);
            }
        }
        // EOB = 256 (7 bits of 0)
        bw.push_bits_msb(0, 7);
        bw.finish()
    }

    struct ZipEntrySpec {
        name: String,
        data: Vec<u8>,
        deflate: bool,
        use_zip64: bool,
    }

    fn build_synthetic_zip(entries: &[ZipEntrySpec], force_zip64_eocd: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for spec in entries {
            let crc = crc32_ieee(&spec.data);
            let uncompressed_size = spec.data.len() as u64;
            let (method, payload) = if spec.deflate {
                (8u16, deflate_fixed_literals(&spec.data))
            } else {
                (0u16, spec.data.clone())
            };
            let compressed_size = payload.len() as u64;
            let lfh_offset = out.len() as u64;
            let name_bytes = spec.name.as_bytes();

            // Local file header
            out.extend_from_slice(&LFH_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(compressed_size as u32).to_le_bytes());
            out.extend_from_slice(&(uncompressed_size as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central directory entry
            let mut z64_extra = Vec::new();
            let (cd_uncomp, cd_comp, cd_off) = if spec.use_zip64 {
                z64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
                z64_extra.extend_from_slice(&24u16.to_le_bytes());
                z64_extra.extend_from_slice(&uncompressed_size.to_le_bytes());
                z64_extra.extend_from_slice(&compressed_size.to_le_bytes());
                z64_extra.extend_from_slice(&lfh_offset.to_le_bytes());
                (u32::MAX, u32::MAX, u32::MAX)
            } else {
                (
                    uncompressed_size as u32,
                    compressed_size as u32,
                    lfh_offset as u32,
                )
            };

            cd.extend_from_slice(&CD_SIG.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&cd_comp.to_le_bytes());
            cd.extend_from_slice(&cd_uncomp.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&cd_off.to_le_bytes());
            cd.extend_from_slice(name_bytes);
            cd.extend_from_slice(&z64_extra);
        }

        let cd_offset = out.len() as u64;
        let cd_size = cd.len() as u64;
        out.extend_from_slice(&cd);

        let entry_count = entries.len() as u64;
        if force_zip64_eocd {
            let z64_eocd_offset = out.len() as u64;
            out.extend_from_slice(&ZIP64_EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&44u64.to_le_bytes()); // size of remaining record
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&entry_count.to_le_bytes());
            out.extend_from_slice(&entry_count.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());

            // ZIP64 EOCD Locator
            out.extend_from_slice(&ZIP64_EOCD_LOCATOR_SIG.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&z64_eocd_offset.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());

            // Standard EOCD with sentinels
            out.extend_from_slice(&EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
        } else {
            out.extend_from_slice(&EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&(entry_count as u16).to_le_bytes());
            out.extend_from_slice(&(entry_count as u16).to_le_bytes());
            out.extend_from_slice(&(cd_size as u32).to_le_bytes());
            out.extend_from_slice(&(cd_offset as u32).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
        }

        out
    }

    fn make_class_bytes(name: &str, major: u16) -> Vec<u8> {
        let mut b = ClassBuilder::new(name);
        b.version(major, 0);
        b.build()
    }

    #[test]
    fn scans_stored_deflated_zip64_and_multi_release_jar() {
        let v8 = make_class_bytes("com/example/Foo", 52);
        let v11 = make_class_bytes("com/example/Foo", 55);
        let v17 = make_class_bytes("com/example/Foo", 61);
        let v24 = make_class_bytes("com/example/Foo", 68);
        let bar = make_class_bytes("com/example/Bar", 65);
        let mod_info = make_class_bytes("module-info", 53);
        let pkg_info = make_class_bytes("com/example/package-info", 65);

        let jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "com/example/".to_string(),
                    data: vec![],
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "module-info.class".to_string(),
                    data: mod_info.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/9/module-info.class".to_string(),
                    data: mod_info,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/package-info.class".to_string(),
                    data: pkg_info,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: v8.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/11/com/example/Foo.class".to_string(),
                    data: v11,
                    deflate: true,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Foo.class".to_string(),
                    data: v17.clone(),
                    deflate: true,
                    use_zip64: true,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/24/com/example/Foo.class".to_string(),
                    data: v24.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Bar.class".to_string(),
                    data: bar.clone(),
                    deflate: true,
                    use_zip64: true,
                },
            ],
            true,
        );

        // Target release 17 -> selects v17 for Foo, skips v8/v11 (shadowed) + v24 (above target).
        let (classes_17, skipped_17) =
            scan_jar_class_entries(&jar, "test.jar", Some(17)).unwrap();
        assert_eq!(skipped_17, 3);
        assert_eq!(classes_17.len(), 2);
        let foo_17 = classes_17
            .iter()
            .find(|c| c.internal_name == "com/example/Foo")
            .unwrap();
        assert_eq!(foo_17.bytes, v17);

        // Default release (None -> 25) -> selects v24 for Foo.
        let (classes_def, skipped_def) = scan_jar_class_entries(&jar, "test.jar", None).unwrap();
        assert_eq!(skipped_def, 3);
        let foo_def = classes_def
            .iter()
            .find(|c| c.internal_name == "com/example/Foo")
            .unwrap();
        assert_eq!(foo_def.bytes, v24);

        // Target release 8 -> selects base v8 for Foo.
        let (classes_8, skipped_8) = scan_jar_class_entries(&jar, "test.jar", Some(8)).unwrap();
        assert_eq!(skipped_8, 3);
        let foo_8 = classes_8
            .iter()
            .find(|c| c.internal_name == "com/example/Foo")
            .unwrap();
        assert_eq!(foo_8.bytes, v8);
    }

    #[test]
    fn scans_classpath_parallel_with_first_entry_wins_and_deterministic_fingerprint() {
        let dir = TempDir::new().unwrap();
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/example")).unwrap();

        let foo_dir_bytes = make_class_bytes("com/example/Foo", 65);
        let alpha_bytes = make_class_bytes("com/example/Alpha", 65);
        let foo_jar_bytes = make_class_bytes("com/example/Foo", 52);
        let beta_bytes = make_class_bytes("com/example/Beta", 65);

        fs::write(classes_dir.join("com/example/Foo.class"), &foo_dir_bytes).unwrap();
        fs::write(classes_dir.join("com/example/Alpha.class"), &alpha_bytes).unwrap();
        // Corrupt class file in directory -> skipped_invalid
        fs::write(classes_dir.join("com/example/Broken.class"), b"not-a-class").unwrap();
        fs::write(
            classes_dir.join("com/example/package-info.class"),
            &alpha_bytes,
        )
        .unwrap();

        let jar_path = dir.path().join("lib.jar");
        let jar_bytes = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: foo_jar_bytes,
                    deflate: true,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Beta.class".to_string(),
                    data: beta_bytes.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        fs::write(&jar_path, &jar_bytes).unwrap();

        let missing_path = dir.path().join("does-not-exist.jar");
        let cp = vec![classes_dir.clone(), jar_path.clone(), missing_path];

        let res = scan_classpath(&cp).unwrap();
        assert_eq!(res.dir_count, 1);
        assert_eq!(res.jar_count, 1);
        assert_eq!(res.skipped_invalid, 2); // Broken.class + missing_path
        assert_eq!(
            res.classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["com/example/Alpha", "com/example/Beta", "com/example/Foo"]
        );
        // First-entry-wins: Foo comes from classes_dir, not lib.jar
        let foo = res
            .classes
            .iter()
            .find(|c| c.internal_name == "com/example/Foo")
            .unwrap();
        assert_eq!(foo.bytes, foo_dir_bytes);

        // Deterministic fingerprint regardless of JAR vs directory packaging
        let jar_only_all = dir.path().join("all.jar");
        let all_jar_bytes = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "com/example/Beta.class".to_string(),
                    data: beta_bytes,
                    deflate: true,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Alpha.class".to_string(),
                    data: alpha_bytes,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: foo_dir_bytes,
                    deflate: true,
                    use_zip64: false,
                },
            ],
            false,
        );
        fs::write(&jar_only_all, &all_jar_bytes).unwrap();

        let fp1 = compute_classpath_fingerprint(&cp).unwrap();
        let fp2 = compute_classpath_fingerprint(&[jar_only_all]).unwrap();
        assert_eq!(res.classpath_sha256, fp1);
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn loose_class_file_entries_are_loaded_and_unreadable_ones_reported() {
        let dir = TempDir::new().unwrap();
        let pkg = dir.path().join("com/example");
        fs::create_dir_all(&pkg).unwrap();
        let foo = make_class_bytes("com/example/Foo", 61);
        fs::write(pkg.join("Foo.class"), &foo).unwrap();
        fs::write(pkg.join("Garbage.class"), b"not-a-class").unwrap();
        // Valid magic but unsupported major version (< 45) -> header passes, parse fails.
        fs::write(pkg.join("Legacy.class"), make_class_bytes("com/example/Legacy", 44)).unwrap();

        let res = scan_classpath(&[
            pkg.join("Foo.class"),
            pkg.join("Garbage.class"),
            pkg.join("Legacy.class"),
        ])
        .unwrap();
        assert_eq!(
            res.classes.iter().map(|c| c.internal_name.as_str()).collect::<Vec<_>>(),
            vec!["com/example/Foo"]
        );
        assert_eq!(res.classes[0].bytes, foo);
        assert_eq!(res.invalid_classes.len(), 2);
        assert!(res.invalid_classes[0].origin.ends_with("Garbage.class"));
        assert!(res.invalid_classes[0].reason.contains("not a class file"));
        assert!(res.invalid_classes[1].origin.ends_with("Legacy.class"));
        assert!(res.invalid_classes[1].reason.contains("major version"));

        // Directory scans report unreadable class files too.
        let dir_res = scan_classpath(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(dir_res.invalid_classes.len(), 1);
        assert!(dir_res.invalid_classes[0].origin.ends_with("Garbage.class"));
    }

    #[test]
    fn validate_classpath_entries_rejects_missing_and_unsupported_paths() {
        let dir = TempDir::new().unwrap();
        let txt = dir.path().join("notes.txt");
        fs::write(&txt, b"x").unwrap();
        let cls = dir.path().join("A.class");
        fs::write(&cls, make_class_bytes("A", 61)).unwrap();

        validate_classpath_entries(&[dir.path().to_path_buf(), cls]).unwrap();
        let missing = dir.path().join("nope/classes");
        let err = validate_classpath_entries(&[missing.clone()]).unwrap_err().to_string();
        assert!(err.contains("does not exist") && err.contains(&missing.display().to_string()));
        let err = validate_classpath_entries(&[txt.clone()]).unwrap_err().to_string();
        assert!(err.contains("notes.txt") && err.contains("not a directory"));
        assert!(validate_classpath_entries(&[]).is_err());
    }

    #[test]
    fn corrupt_or_empty_jar_is_recorded_as_invalid_without_aborting_classpath_scan() {
        // Direct call on corrupt/empty JAR bytes still returns Err.
        assert!(scan_jar_class_entries(&[], "empty.jar", None).is_err());
        assert!(scan_jar_class_entries(b"not-a-zip", "corrupt.jar", None).is_err());

        let dir = TempDir::new().unwrap();
        let empty_jar = dir.path().join("empty.jar");
        let corrupt_jar = dir.path().join("corrupt.jar");
        let valid_jar = dir.path().join("valid.jar");
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/example")).unwrap();

        fs::write(&empty_jar, &[]).unwrap();
        fs::write(&corrupt_jar, b"PK\x03\x04truncated-junk").unwrap();

        let from_jar = make_class_bytes("com/example/FromJar", 65);
        let from_dir = make_class_bytes("com/example/FromDir", 65);
        fs::write(
            &valid_jar,
            build_synthetic_zip(
                &[ZipEntrySpec {
                    name: "com/example/FromJar.class".to_string(),
                    data: from_jar,
                    deflate: false,
                    use_zip64: false,
                }],
                false,
            ),
        )
        .unwrap();
        fs::write(classes_dir.join("com/example/FromDir.class"), from_dir).unwrap();

        let res = scan_classpath_with_release(
            &[empty_jar.clone(), corrupt_jar.clone(), valid_jar, classes_dir],
            None,
        )
        .unwrap();
        assert_eq!(
            res.classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["com/example/FromDir", "com/example/FromJar"]
        );
        assert_eq!(res.jar_count, 1);
        assert_eq!(res.dir_count, 1);
        assert_eq!(res.invalid_classes.len(), 2);
        assert_eq!(res.skipped_invalid, 2);
        assert!(res
            .invalid_classes
            .iter()
            .any(|i| i.origin == empty_jar.to_string_lossy()));
        assert!(res
            .invalid_classes
            .iter()
            .any(|i| i.origin == corrupt_jar.to_string_lossy()));
    }

    #[test]
    fn jep238_manifest_gates_multi_release_and_duplicate_base_entries_are_not_counted() {
        let base_foo = make_class_bytes("com/example/Foo", 52);
        let v17_foo = make_class_bytes("com/example/Foo", 61);
        let dup_base_foo = make_class_bytes("com/example/Foo", 55);

        // 1. No Multi-Release: true in MANIFEST.MF -> selects base Foo, skips v17.
        let no_mr_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nCreated-By: test\r\n\r\nName: com/example/Foo.class\r\nMulti-Release: true\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Foo.class".to_string(),
                    data: v17_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes_no_mr, skipped_no_mr) =
            scan_jar_class_entries(&no_mr_jar, "no-mr.jar", Some(21)).unwrap();
        assert_eq!(classes_no_mr.len(), 1);
        assert_eq!(classes_no_mr[0].bytes, base_foo);
        assert_eq!(skipped_no_mr, 1);

        // 2. With folded/case-insensitive Multi-Release: true -> selects v17 Foo.
        let mr_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Foo.class".to_string(),
                    data: v17_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                // Manifest appears after versioned entry in CD and uses continuation line.
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\nmulti-release:\n  TRUE\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes_mr, skipped_mr) =
            scan_jar_class_entries(&mr_jar, "mr.jar", Some(21)).unwrap();
        assert_eq!(classes_mr.len(), 1);
        assert_eq!(classes_mr[0].bytes, v17_foo);
        assert_eq!(skipped_mr, 1);

        // 3. Duplicate base entries (shaded JAR) must NOT increment skipped_multi_release.
        let shaded_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: dup_base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes_shaded, skipped_shaded) =
            scan_jar_class_entries(&shaded_jar, "shaded.jar", None).unwrap();
        assert_eq!(classes_shaded.len(), 1);
        assert_eq!(classes_shaded[0].bytes, dup_base_foo);
        assert_eq!(skipped_shaded, 0);
    }

    #[test]
    fn aa_stat_01_duplicate_jar_entries_retain_last_entry_matching_zipfile_get_entry() {
        let mut first_cls = ClassBuilder::new("com/example/Dup");
        first_cls.version(52, 0);
        first_cls.add_field(0x0001, "fromFirst", "I");
        let first_bytes = first_cls.build();

        let mut last_cls = ClassBuilder::new("com/example/Dup");
        last_cls.version(52, 0);
        last_cls.add_field(0x0001, "fromLast", "I");
        let last_bytes = last_cls.build();

        let base_dup_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "com/example/Dup.class".to_string(),
                    data: first_bytes.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Dup.class".to_string(),
                    data: last_bytes.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes, skipped) =
            scan_jar_class_entries(&base_dup_jar, "dup-base.jar", Some(21)).unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].bytes, last_bytes);
        assert_eq!(skipped, 0);

        let mut v17_first = ClassBuilder::new("com/example/Dup");
        v17_first.version(61, 0);
        v17_first.add_field(0x0001, "v17First", "I");
        let v17_first_bytes = v17_first.build();

        let mut v17_last = ClassBuilder::new("com/example/Dup");
        v17_last.version(61, 0);
        v17_last.add_field(0x0001, "v17Last", "I");
        let v17_last_bytes = v17_last.build();

        let mut v9_cls = ClassBuilder::new("com/example/Dup");
        v9_cls.version(53, 0);
        let v9_bytes = v9_cls.build();

        let mr_dup_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Dup.class".to_string(),
                    data: first_bytes,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Dup.class".to_string(),
                    data: v17_first_bytes,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Dup.class".to_string(),
                    data: v17_last_bytes.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/9/com/example/Dup.class".to_string(),
                    data: v9_bytes,
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (mr_classes, mr_skipped) =
            scan_jar_class_entries(&mr_dup_jar, "mr-dup.jar", Some(21)).unwrap();
        assert_eq!(mr_classes.len(), 1);
        assert_eq!(mr_classes[0].bytes, v17_last_bytes);
        // Base and v9 were skipped due to multi-release selection; duplicate v17 is an exact-path overwrite.
        assert_eq!(mr_skipped, 2);
    }

    #[test]
    fn manifest_cr_only_line_endings_handle_multi_release_and_section_boundaries() {
        let base_foo = make_class_bytes("com/example/Foo", 52);
        let v17_foo = make_class_bytes("com/example/Foo", 61);

        // 1. Standalone CR (`\r`) line endings in main section select v17 Foo.
        let cr_mr_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\rMulti-Release: true\r".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Foo.class".to_string(),
                    data: v17_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes_cr, skipped_cr) =
            scan_jar_class_entries(&cr_mr_jar, "cr-mr.jar", Some(21)).unwrap();
        assert_eq!(classes_cr.len(), 1);
        assert_eq!(classes_cr[0].bytes, v17_foo);
        assert_eq!(skipped_cr, 1);

        // 2. Standalone CR with continuation line selects v17 Foo.
        let cr_cont_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\rMulti-Release:\r  true\r".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Foo.class".to_string(),
                    data: v17_foo,
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes_cont, skipped_cont) =
            scan_jar_class_entries(&cr_cont_jar, "cr-cont.jar", Some(21)).unwrap();
        assert_eq!(classes_cont.len(), 1);
        assert_ne!(classes_cont[0].bytes, base_foo);
        assert_eq!(skipped_cont, 1);

        // 3. Consecutive CR (`\r\r`) terminates the main section, so per-entry Multi-Release is ignored.
        let cr_entry_only_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\rCreated-By: test\r\rName: com/example/Foo.class\rMulti-Release: true\r".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Foo.class".to_string(),
                    data: base_foo.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/com/example/Foo.class".to_string(),
                    data: make_class_bytes("com/example/Foo", 61),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes_entry, skipped_entry) =
            scan_jar_class_entries(&cr_entry_only_jar, "cr-entry.jar", Some(21)).unwrap();
        assert_eq!(classes_entry.len(), 1);
        assert_eq!(classes_entry[0].bytes, base_foo);
        assert_eq!(skipped_entry, 1);
    }

    #[test]
    fn rejects_sub_java9_multi_release_version_directories() {
        let v0 = make_class_bytes("com/example/OnlyV0", 52);
        let v8 = make_class_bytes("com/example/OnlyV8", 52);
        let base_bar = make_class_bytes("com/example/Bar", 52);
        let bad_v8_bar = make_class_bytes("com/example/Bar", 55);
        let valid_v9_bar = make_class_bytes("com/example/Bar", 53);
        let plus9 = make_class_bytes("com/example/Plus9", 53);

        // Non-MR JAR containing versions/0/... must not promote it to a base class.
        let non_mr_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/versions/0/com/example/OnlyV0.class".to_string(),
                    data: v0.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Bar.class".to_string(),
                    data: base_bar.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (non_mr_classes, non_mr_skipped) =
            scan_jar_class_entries(&non_mr_jar, "non-mr.jar", Some(21)).unwrap();
        assert_eq!(
            non_mr_classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["com/example/Bar"]
        );
        assert_eq!(non_mr_skipped, 0);

        // MR JAR with versions/0..=8 and +9 rejects all versions < 9 while keeping valid >= 9.
        let mr_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/0/com/example/OnlyV0.class".to_string(),
                    data: v0,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/1/com/example/OnlyV8.class".to_string(),
                    data: v8.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/8/com/example/OnlyV8.class".to_string(),
                    data: v8.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/+9/com/example/Plus9.class".to_string(),
                    data: plus9,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/09/com/example/LeadingZero9.class".to_string(),
                    data: v8.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/017/com/example/Bar.class".to_string(),
                    data: bad_v8_bar.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/09/com/example/Bar.class".to_string(),
                    data: bad_v8_bar.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "com/example/Bar.class".to_string(),
                    data: base_bar.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/8/com/example/Bar.class".to_string(),
                    data: bad_v8_bar,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/9/com/example/Bar.class".to_string(),
                    data: valid_v9_bar.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (mr_classes, mr_skipped) =
            scan_jar_class_entries(&mr_jar, "mr.jar", Some(21)).unwrap();
        assert_eq!(mr_classes.len(), 1);
        assert_eq!(mr_classes[0].internal_name, "com/example/Bar");
        assert_eq!(mr_classes[0].bytes, valid_v9_bar);
        assert_eq!(mr_skipped, 1);

        // Target release 8 selects base Bar, never versions/8 or versions/9.
        let (mr8_classes, _) = scan_jar_class_entries(&mr_jar, "mr.jar", Some(8)).unwrap();
        assert_eq!(mr8_classes.len(), 1);
        assert_eq!(mr8_classes[0].bytes, base_bar);
    }

    #[test]
    fn ignores_coincidental_zip64_locator_signature_with_u64_max_in_entry_comment() {
        let foo = make_class_bytes("com/example/Foo", 65);
        let crc = crc32_ieee(&foo);
        let name = b"com/example/Foo.class";
        let mut comment = b"comment-with-fake-locator-".to_vec();
        // Exact 20-byte ZIP64 EOCD locator pattern ending at eocd_off with z64_off = u64::MAX.
        comment.extend_from_slice(&ZIP64_EOCD_LOCATOR_SIG.to_le_bytes());
        comment.extend_from_slice(&0u32.to_le_bytes());
        comment.extend_from_slice(&u64::MAX.to_le_bytes());
        comment.extend_from_slice(&1u32.to_le_bytes());

        let mut jar = Vec::new();
        jar.extend_from_slice(&LFH_SIG.to_le_bytes());
        jar.extend_from_slice(&20u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&crc.to_le_bytes());
        jar.extend_from_slice(&(foo.len() as u32).to_le_bytes());
        jar.extend_from_slice(&(foo.len() as u32).to_le_bytes());
        jar.extend_from_slice(&(name.len() as u16).to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(name);
        jar.extend_from_slice(&foo);

        let cd_offset = jar.len() as u32;
        jar.extend_from_slice(&CD_SIG.to_le_bytes());
        jar.extend_from_slice(&20u16.to_le_bytes());
        jar.extend_from_slice(&20u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&crc.to_le_bytes());
        jar.extend_from_slice(&(foo.len() as u32).to_le_bytes());
        jar.extend_from_slice(&(foo.len() as u32).to_le_bytes());
        jar.extend_from_slice(&(name.len() as u16).to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u32.to_le_bytes());
        jar.extend_from_slice(&0u32.to_le_bytes());
        jar.extend_from_slice(name);
        jar.extend_from_slice(&comment);

        let cd_size = (jar.len() as u32) - cd_offset;
        jar.extend_from_slice(&EOCD_SIG.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&1u16.to_le_bytes());
        jar.extend_from_slice(&1u16.to_le_bytes());
        jar.extend_from_slice(&cd_size.to_le_bytes());
        jar.extend_from_slice(&cd_offset.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());

        let (classes, skipped) = scan_jar_class_entries(&jar, "comment.jar", None)
            .expect("coincidental locator bytes inside valid ordinary ZIP comment must not panic or fail");
        assert_eq!(skipped, 0);
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].internal_name, "com/example/Foo");
        assert_eq!(classes[0].bytes, foo);

        // Even if standard EOCD also had a non-layout sentinel (e.g. total_entries = u16::MAX)
        // with coincidental locator bytes pointing to u64::MAX, it must not panic.
        let mut sentinel_jar = jar.clone();
        let eocd_pos = sentinel_jar.len() - 22;
        sentinel_jar[eocd_pos + 10..eocd_pos + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        let (sentinel_classes, _) = scan_jar_class_entries(&sentinel_jar, "sentinel.jar", None)
            .expect("invalid coincidental ZIP64 locator must be ignored without panicking");
        assert_eq!(sentinel_classes.len(), 1);
        assert_eq!(sentinel_classes[0].bytes, foo);
    }

    #[test]
    fn corrupt_zip64_with_overflow_offset_and_cd_sentinel_errors_without_panicking() {
        let mut jar = Vec::new();
        // ZIP64 locator with u64::MAX offset right before EOCD that has u32::MAX cd_offset sentinel.
        jar.extend_from_slice(&ZIP64_EOCD_LOCATOR_SIG.to_le_bytes());
        jar.extend_from_slice(&0u32.to_le_bytes());
        jar.extend_from_slice(&u64::MAX.to_le_bytes());
        jar.extend_from_slice(&1u32.to_le_bytes());

        jar.extend_from_slice(&EOCD_SIG.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());
        jar.extend_from_slice(&u16::MAX.to_le_bytes());
        jar.extend_from_slice(&u16::MAX.to_le_bytes());
        jar.extend_from_slice(&u32::MAX.to_le_bytes());
        jar.extend_from_slice(&u32::MAX.to_le_bytes());
        jar.extend_from_slice(&0u16.to_le_bytes());

        let err = scan_jar_class_entries(&jar, "corrupt-z64.jar", None).unwrap_err();
        assert!(
            format!("{err:#}").contains("central directory"),
            "unexpected error: {err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn scans_symlinked_class_files_and_skips_broken_or_loop_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let classes_dir = dir.path().join("classes");
        let external_dir = dir.path().join("external");
        fs::create_dir_all(classes_dir.join("com/example")).unwrap();
        fs::create_dir_all(&external_dir).unwrap();

        let linked_bytes = make_class_bytes("com/example/Linked", 65);
        let target_file = external_dir.join("Target.class");
        fs::write(&target_file, &linked_bytes).unwrap();

        let regular_bytes = make_class_bytes("com/example/Regular", 65);
        fs::write(classes_dir.join("com/example/Regular.class"), &regular_bytes).unwrap();

        // Symlinked .class file pointing to a valid .class file outside classes_dir.
        symlink(&target_file, classes_dir.join("com/example/Linked.class")).unwrap();
        // Broken symlinked .class file should be skipped gracefully.
        symlink(
            external_dir.join("Missing.class"),
            classes_dir.join("com/example/Broken.class"),
        )
        .unwrap();
        // Directory symlink loop must not hang or fail directory traversal.
        symlink(&classes_dir, classes_dir.join("com/example/loop_dir")).unwrap();

        let res = scan_classpath(&[classes_dir]).unwrap();
        assert_eq!(res.dir_count, 1);
        assert_eq!(res.skipped_invalid, 0);
        assert_eq!(
            res.classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["com/example/Linked", "com/example/Regular"]
        );
        let linked = res
            .classes
            .iter()
            .find(|c| c.internal_name == "com/example/Linked")
            .unwrap();
        assert_eq!(linked.bytes, linked_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn u_stat_02_traverses_symlinked_package_dirs_tracks_diamonds_and_marks_cycles_incomplete() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let classes_dir = dir.path().join("classes");
        let ext_acme = dir.path().join("external_acme");
        let shared_leaf = dir.path().join("shared_leaf");
        fs::create_dir_all(classes_dir.join("com")).unwrap();
        fs::create_dir_all(ext_acme.join("sub")).unwrap();
        fs::create_dir_all(&shared_leaf).unwrap();

        let mut pkg_cls = ClassBuilder::new("com/acme/FromPkgLink");
        pkg_cls.version(65, 0);
        let bytes_v1 = pkg_cls.build();
        pkg_cls.add_field(0x0001, "extra", "I");
        let bytes_v2 = pkg_cls.build();

        let deep_bytes = make_class_bytes("com/acme/sub/Deep", 65);
        let shared_a_bytes = make_class_bytes("com/a/Shared", 65);
        let extra_acme_bytes = make_class_bytes("com/acme/Extra", 65);
        let shared_diamond_dir = dir.path().join("shared_diamond_res");
        fs::create_dir_all(&shared_diamond_dir).unwrap();
        fs::write(shared_diamond_dir.join("marker.txt"), b"diamond").unwrap();

        fs::write(ext_acme.join("FromPkgLink.class"), &bytes_v1).unwrap();
        fs::write(ext_acme.join("Extra.class"), &extra_acme_bytes).unwrap();
        fs::write(ext_acme.join("sub/Deep.class"), &deep_bytes).unwrap();
        fs::write(shared_leaf.join("Shared.class"), &shared_a_bytes).unwrap();

        // Symlinked package directory + diamond non-class symlinks pointing to the same canonical target.
        symlink(&ext_acme, classes_dir.join("com/acme")).unwrap();
        symlink(&shared_leaf, classes_dir.join("com/a")).unwrap();
        symlink(&shared_diamond_dir, classes_dir.join("com/diamond_one")).unwrap();
        symlink(&shared_diamond_dir, classes_dir.join("com/diamond_two")).unwrap();

        let (raw_files, raw_notes) = collect_directory_files_with_symlinks(&classes_dir).unwrap();
        assert!(raw_notes.is_empty(), "diamond symlinks must not trigger cycle notes: {raw_notes:?}");
        let raw_rels: Vec<&str> = raw_files.iter().map(|f| f.rel_display.as_str()).collect();
        assert!(raw_rels.contains(&"com/diamond_one/marker.txt"));
        assert!(raw_rels.contains(&"com/diamond_two/marker.txt"));

        let res1 = scan_classpath(std::slice::from_ref(&classes_dir)).unwrap();
        assert!(!res1.incomplete, "unexpected notes: {:?}", res1.scan_notes);
        assert!(res1.scan_notes.is_empty());
        assert_eq!(
            res1.classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "com/a/Shared",
                "com/acme/Extra",
                "com/acme/FromPkgLink",
                "com/acme/sub/Deep",
            ]
        );

        // Mutating class bytes behind symlinked package directory changes classpath_sha256.
        fs::write(ext_acme.join("FromPkgLink.class"), &bytes_v2).unwrap();
        let res2 = scan_classpath(std::slice::from_ref(&classes_dir)).unwrap();
        assert_ne!(res1.classpath_sha256, res2.classpath_sha256);

        // Cyclic symlinked directory marks scan + bytecode audit report incomplete with notes.
        symlink(&classes_dir, ext_acme.join("cycle_to_root")).unwrap();
        let res_cycle = scan_classpath(std::slice::from_ref(&classes_dir)).unwrap();
        assert!(res_cycle.incomplete);
        assert!(
            res_cycle.scan_notes.iter().any(|n| n.contains("cyclic")),
            "expected cyclic note, got {:?}",
            res_cycle.scan_notes
        );
        assert_eq!(res_cycle.classes.len(), 4);

        let audit_rep =
            super::super::audit_classpath(std::slice::from_ref(&classes_dir), false, None, None)
                .unwrap();
        assert!(audit_rep.incomplete);
        assert!(
            audit_rep.analysis_notes.iter().any(|n| n.contains("cyclic")),
            "expected cyclic analysis note, got {:?}",
            audit_rep.analysis_notes
        );

        // Dangling symlink (without cycle) also marks scan incomplete.
        fs::remove_file(ext_acme.join("cycle_to_root")).unwrap();
        symlink(dir.path().join("missing/Ghost.class"), ext_acme.join("Ghost.class")).unwrap();
        let res_broken = scan_classpath(std::slice::from_ref(&classes_dir)).unwrap();
        assert!(res_broken.incomplete);
        assert!(
            !res_broken.scan_notes.is_empty(),
            "expected note for dangling symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ah_stat_10_non_utf8_directory_keys_never_collide() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root_key = ResourcePathKey::Utf8(String::new());
        let (pkg_key, pkg_disp) = root_key.join_segment("", OsStr::new("pkg"));
        let (k_80, d_80) = pkg_key.join_segment(&pkg_disp, OsStr::from_bytes(b"Cls\x80.class"));
        let (k_81, d_81) = pkg_key.join_segment(&pkg_disp, OsStr::from_bytes(b"Cls\x81.class"));
        let (k_fffd, d_fffd) = pkg_key.join_segment(&pkg_disp, OsStr::new("Cls\u{FFFD}.class"));

        assert_eq!(d_80, "pkg/Cls\u{FFFD}.class");
        assert_eq!(d_81, "pkg/Cls\u{FFFD}.class");
        assert_eq!(d_fffd, "pkg/Cls\u{FFFD}.class");
        assert_ne!(k_80, k_81);
        assert_ne!(k_80, k_fffd);
        assert_ne!(k_81, k_fffd);

        let (c_80, cd_80) = dir_class_identity(&k_80, &d_80).unwrap();
        let (c_81, cd_81) = dir_class_identity(&k_81, &d_81).unwrap();
        let (c_fffd, cd_fffd) = dir_class_identity(&k_fffd, &d_fffd).unwrap();
        assert_eq!(cd_80, "pkg/Cls\u{FFFD}");
        assert_eq!(cd_81, "pkg/Cls\u{FFFD}");
        assert_eq!(cd_fffd, "pkg/Cls\u{FFFD}");
        assert_ne!(c_80, c_81);
        assert_ne!(c_80, c_fffd);
        assert_ne!(c_81, c_fffd);

        // Classpath deduplication via ResourcePathKey retains distinct non-UTF-8 keys
        // rather than colliding under lossy `internal_name`.
        let mut seen = HashSet::new();
        assert!(seen.insert(c_80.clone()));
        assert!(seen.insert(c_81.clone()));
        assert!(seen.insert(c_fffd.clone()));
        assert!(!seen.insert(c_80));

        // End-to-end directory walk when OS allows raw non-UTF-8 filenames (Linux tmpfs/ext4).
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir.path().join("pkg");
        fs::create_dir_all(&pkg_dir).unwrap();
        let p_80 = pkg_dir.join(OsStr::from_bytes(b"res\x80.txt"));
        let p_81 = pkg_dir.join(OsStr::from_bytes(b"res\x81.txt"));
        if fs::write(&p_80, b"a").is_ok() && fs::write(&p_81, b"b").is_ok() {
            let (walked, notes) = collect_directory_files_with_symlinks(dir.path()).unwrap();
            assert!(notes.is_empty(), "{notes:?}");
            assert_eq!(walked.len(), 2);
            assert_ne!(walked[0].key, walked[1].key);
        }
    }

    #[test]
    fn ab_stat_06_rejects_leading_slash_class_and_manifest_entries() {
        assert_eq!(classify_entry_path("/p/C.class"), None);
        assert_eq!(classify_entry_path("\\p\\C.class"), None);
        assert_eq!(
            classify_entry_path("META-INF/versions/17//p/C.class"),
            None
        );
        assert!(!is_manifest_path("/META-INF/MANIFEST.MF"));
        assert!(is_manifest_path("META-INF/MANIFEST.MF"));

        let legit = make_class_bytes("p/C", 65);
        let bogus = make_class_bytes("p/Bogus", 65);
        let v17_class = make_class_bytes("p/MrOnly", 65);

        // 1. JAR with legitimate `p/C.class` followed by `/p/C.class` must keep legitimate `p/C.class`.
        let jar_with_shadow = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "p/C.class".to_string(),
                    data: legit.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "/p/C.class".to_string(),
                    data: bogus.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes, _) = scan_jar_class_entries(&jar_with_shadow, "shadow.jar", None).unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].internal_name, "p/C");
        assert_eq!(classes[0].bytes, legit);

        // 2. JAR containing only `/p/C.class` and `/META-INF/MANIFEST.MF` exposes neither.
        let jar_leading_only = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "/META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "/p/C.class".to_string(),
                    data: bogus,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/p/MrOnly.class".to_string(),
                    data: v17_class,
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (leading_classes, _) =
            scan_jar_class_entries(&jar_leading_only, "leading.jar", Some(21)).unwrap();
        assert!(
            leading_classes.is_empty(),
            "leading-slash class or manifest must not activate: {leading_classes:?}"
        );
    }

    #[test]
    fn ac_stat_06_preserves_backslashes_and_classifies_canonical_forward_slash_only() {
        assert_eq!(classify_entry_path("p\\C.class"), None);
        assert_eq!(classify_entry_path("\\p\\C.class"), None);
        assert_eq!(
            classify_entry_path("META-INF\\versions\\17\\p\\C.class"),
            None
        );
        assert_eq!(
            classify_entry_path("META-INF/versions/17/p\\C.class"),
            None
        );
        assert_eq!(
            classify_entry_path("p/C.class"),
            Some((0, "p/C".to_string()))
        );
        assert!(!is_manifest_path("META-INF\\MANIFEST.MF"));
        assert!(!is_manifest_path("meta-inf\\manifest.mf"));
        assert!(is_manifest_path("META-INF/MANIFEST.MF"));

        let legit = make_class_bytes("p/C", 65);
        let bogus = make_class_bytes("p/Bogus", 65);
        let v17_class = make_class_bytes("p/MrOnly", 65);

        // 1. `p\C.class` must not shadow or replace `p/C.class`.
        let jar_shadow = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "p/C.class".to_string(),
                    data: legit.clone(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "p\\C.class".to_string(),
                    data: bogus.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (classes, _) = scan_jar_class_entries(&jar_shadow, "bs-shadow.jar", None).unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].internal_name, "p/C");
        assert_eq!(classes[0].bytes, legit);

        // 2. `META-INF\MANIFEST.MF` must not enable Multi-Release, and `p\C.class` alone exposes nothing.
        let jar_bs_only = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF\\MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "p\\C.class".to_string(),
                    data: bogus,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/p/MrOnly.class".to_string(),
                    data: v17_class,
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (bs_classes, _) =
            scan_jar_class_entries(&jar_bs_only, "bs-only.jar", Some(21)).unwrap();
        assert!(
            bs_classes.is_empty(),
            "backslash class or manifest must not activate: {bs_classes:?}"
        );
    }

    #[test]
    fn ad_stat_09_directory_discovery_requires_exact_lowercase_class_suffix() {
        let dir = TempDir::new().unwrap();
        let upper_dir = dir.path().join("upper_classes");
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(upper_dir.join("com/example")).unwrap();
        fs::create_dir_all(classes_dir.join("com/example")).unwrap();

        let mut real_cls = ClassBuilder::new("com/example/Foo");
        real_cls.version(65, 0);
        real_cls.add_field(0x0001, "realField", "I");
        let real_bytes = real_cls.build();

        let mut upper_cls = ClassBuilder::new("com/example/Foo");
        upper_cls.version(65, 0);
        upper_cls.add_field(0x0001, "shadowField", "I");
        let upper_bytes = upper_cls.build();

        // Only `Foo.CLASS` / `Other.Class` in directory -> ignored (matches JAR entry behavior).
        fs::write(upper_dir.join("com/example/Foo.CLASS"), &upper_bytes).unwrap();
        fs::write(upper_dir.join("com/example/Other.Class"), &upper_bytes).unwrap();
        let upper_only = scan_classpath(std::slice::from_ref(&upper_dir)).unwrap();
        assert!(
            upper_only.classes.is_empty(),
            "uppercase .CLASS in directory must be ignored: {:?}",
            upper_only.classes
        );
        assert_eq!(upper_only.skipped_invalid, 0);

        // Coexisting `Other.Class` in the same dir and `upper_dir/Foo.CLASS` as an earlier
        // classpath entry never shadow `classes_dir/Foo.class`.
        fs::write(classes_dir.join("com/example/Other.Class"), &upper_bytes).unwrap();
        fs::write(classes_dir.join("com/example/Foo.class"), &real_bytes).unwrap();
        let res = scan_classpath(&[upper_dir, classes_dir]).unwrap();
        assert_eq!(res.classes.len(), 1);
        assert_eq!(res.classes[0].internal_name, "com/example/Foo");
        assert_eq!(res.classes[0].bytes, real_bytes);

        let clean_dir = dir.path().join("clean_classes");
        fs::create_dir_all(clean_dir.join("com/example")).unwrap();
        fs::write(clean_dir.join("com/example/Foo.class"), &real_bytes).unwrap();
        let clean_res = scan_classpath(&[clean_dir]).unwrap();
        assert_eq!(res.classpath_sha256, clean_res.classpath_sha256);

        // Explicitly supplied loose `.CLASS` file entry remains supported.
        let loose_upper = dir.path().join("LooseUpper.CLASS");
        let loose_bytes = make_class_bytes("com/example/LooseUpper", 65);
        fs::write(&loose_upper, &loose_bytes).unwrap();
        validate_classpath_entries(std::slice::from_ref(&loose_upper)).unwrap();
        let loose_res = scan_classpath(&[loose_upper]).unwrap();
        assert_eq!(loose_res.classes.len(), 1);
        assert_eq!(loose_res.classes[0].internal_name, "com/example/LooseUpper");
        assert_eq!(loose_res.classes[0].bytes, loose_bytes);
    }

    #[test]
    fn ae_stat_10_validates_this_class_on_winning_dir_and_jar_entries() {
        let dir = TempDir::new().unwrap();
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/acme")).unwrap();

        let real_foo = make_class_bytes("com/acme/Foo", 65);
        let wrong_for_foo = make_class_bytes("com/evil/NotFoo", 65);

        // 1. Directory entry with mismatched `this_class` is invalid and marks scan incomplete.
        fs::write(classes_dir.join("com/acme/Foo.class"), &wrong_for_foo).unwrap();
        let bad_dir_res = scan_classpath(std::slice::from_ref(&classes_dir)).unwrap();
        assert!(bad_dir_res.classes.is_empty());
        assert_eq!(bad_dir_res.skipped_invalid, 1);
        assert!(bad_dir_res.incomplete);
        assert_eq!(bad_dir_res.invalid_classes.len(), 1);
        assert!(bad_dir_res.invalid_classes[0].reason.contains("com/evil/NotFoo"));
        assert!(bad_dir_res.invalid_classes[0].reason.contains("com/acme/Foo"));

        // 2. Winning mismatch in entry 1 blocks even a valid shadowed entry 2.
        let good_dir = dir.path().join("good_classes");
        fs::create_dir_all(good_dir.join("com/acme")).unwrap();
        fs::write(good_dir.join("com/acme/Foo.class"), &real_foo).unwrap();
        let first_bad_res = scan_classpath(&[classes_dir.clone(), good_dir.clone()]).unwrap();
        assert!(first_bad_res.classes.is_empty());
        assert_eq!(first_bad_res.skipped_invalid, 1);
        assert!(first_bad_res.incomplete);

        // 3. Valid winner in entry 1 shadows mismatched entry 2 without false failure.
        let first_good_res = scan_classpath(&[good_dir, classes_dir]).unwrap();
        assert_eq!(first_good_res.classes.len(), 1);
        assert_eq!(first_good_res.skipped_invalid, 0);
        assert!(!first_good_res.incomplete);

        // 4. Archive entry with mismatched `this_class` is also flagged invalid & incomplete.
        let bad_jar = dir.path().join("bad.jar");
        fs::write(
            &bad_jar,
            build_synthetic_zip(
                &[ZipEntrySpec {
                    name: "com/acme/Bar.class".to_string(),
                    data: make_class_bytes("com/evil/WrongBar", 65),
                    deflate: false,
                    use_zip64: false,
                }],
                false,
            ),
        )
        .unwrap();
        let bad_jar_res = scan_classpath(&[bad_jar]).unwrap();
        assert!(bad_jar_res.classes.is_empty());
        assert_eq!(bad_jar_res.skipped_invalid, 1);
        assert!(bad_jar_res.incomplete);
        assert!(bad_jar_res.invalid_classes[0].reason.contains("com/evil/WrongBar"));

        // 5. Loose `.class` file anywhere on disk preserves its own `this_class`.
        let loose = dir.path().join("arbitrary-name.class");
        fs::write(&loose, make_class_bytes("com/acme/LooseClass", 65)).unwrap();
        let loose_res = scan_classpath(&[loose]).unwrap();
        assert_eq!(loose_res.classes.len(), 1);
        assert_eq!(loose_res.classes[0].internal_name, "com/acme/LooseClass");
        assert!(!loose_res.incomplete);
    }

    #[test]
    fn af_stat_08_invalid_winning_class_reserves_resource_name_and_suppresses_shadowed() {
        let dir = TempDir::new().unwrap();
        let bad_dir = dir.path().join("bad_dir");
        let good_dir = dir.path().join("good_dir");
        fs::create_dir_all(bad_dir.join("p")).unwrap();
        fs::create_dir_all(good_dir.join("p")).unwrap();

        let valid_widget = make_class_bytes("p/Widget", 65);
        let valid_other = make_class_bytes("p/Other", 65);

        // 1. Truncated/bad-magic `p/Widget.class` in entry 1 reserves `p/Widget` and suppresses
        //    valid `p/Widget.class` in entry 2 (directory -> directory).
        fs::write(bad_dir.join("p/Widget.class"), b"\xCA\xFE\xBA").unwrap();
        fs::write(good_dir.join("p/Widget.class"), &valid_widget).unwrap();
        fs::write(good_dir.join("p/Other.class"), &valid_other).unwrap();

        let dir_first = scan_classpath(&[bad_dir.clone(), good_dir.clone()]).unwrap();
        assert_eq!(
            dir_first
                .classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["p/Other"]
        );
        assert!(dir_first.incomplete);
        assert_eq!(dir_first.skipped_invalid, 1);
        assert_eq!(dir_first.invalid_classes.len(), 1);
        assert!(dir_first.invalid_classes[0].origin.ends_with("Widget.class"));

        // 2. Truncated `p/Widget.class` in an earlier JAR also suppresses shadowed `p/Widget.class`
        //    in a later JAR or directory.
        let bad_jar = dir.path().join("bad.jar");
        let good_jar = dir.path().join("good.jar");
        fs::write(
            &bad_jar,
            build_synthetic_zip(
                &[ZipEntrySpec {
                    name: "p/Widget.class".to_string(),
                    data: b"not-a-class".to_vec(),
                    deflate: false,
                    use_zip64: false,
                }],
                false,
            ),
        )
        .unwrap();
        fs::write(
            &good_jar,
            build_synthetic_zip(
                &[
                    ZipEntrySpec {
                        name: "p/Widget.class".to_string(),
                        data: valid_widget,
                        deflate: false,
                        use_zip64: false,
                    },
                    ZipEntrySpec {
                        name: "p/Other.class".to_string(),
                        data: valid_other,
                        deflate: false,
                        use_zip64: false,
                    },
                ],
                false,
            ),
        )
        .unwrap();

        let jar_first = scan_classpath(&[bad_jar, good_jar.clone()]).unwrap();
        assert_eq!(
            jar_first
                .classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["p/Other"]
        );
        assert!(jar_first.incomplete);
        assert_eq!(jar_first.invalid_classes.len(), 1);

        // 3. Valid winner in entry 1 shadows invalid entry 2 without spuriously marking incomplete.
        let valid_first = scan_classpath(&[good_jar, bad_dir]).unwrap();
        assert_eq!(
            valid_first
                .classes
                .iter()
                .map(|c| c.internal_name.as_str())
                .collect::<Vec<_>>(),
            vec!["p/Other", "p/Widget"]
        );
        assert!(!valid_first.incomplete);
        assert_eq!(valid_first.skipped_invalid, 0);
        assert!(valid_first.invalid_classes.is_empty());
    }

    #[test]
    fn ag_stat_10_zip_scan_matches_openjdk_multi_release_whitespace_rules() {
        let base = make_class_bytes("p/Target", 52);
        let v17 = make_class_bytes("p/Target", 61);
        let v17_only = make_class_bytes("p/OnlyV17", 61);

        // Trailing space (`Multi-Release: true `), extra leading space (`Multi-Release:  true`),
        // and missing space (`Multi-Release:true`) must NOT activate multi-release scanning.
        for bad_mf in [
            b"Manifest-Version: 1.0\r\nMulti-Release: true \r\n".as_slice(),
            b"Manifest-Version: 1.0\r\nMulti-Release:  true\r\n".as_slice(),
            b"Manifest-Version: 1.0\r\nMulti-Release:true\r\n".as_slice(),
            b"Manifest-Version: 1.0\r\nMulti-Release: true\r\nMulti-Release: true \r\n".as_slice(),
        ] {
            let jar = build_synthetic_zip(
                &[
                    ZipEntrySpec {
                        name: "META-INF/MANIFEST.MF".to_string(),
                        data: bad_mf.to_vec(),
                        deflate: false,
                        use_zip64: false,
                    },
                    ZipEntrySpec {
                        name: "p/Target.class".to_string(),
                        data: base.clone(),
                        deflate: false,
                        use_zip64: false,
                    },
                    ZipEntrySpec {
                        name: "META-INF/versions/17/p/Target.class".to_string(),
                        data: v17.clone(),
                        deflate: false,
                        use_zip64: false,
                    },
                    ZipEntrySpec {
                        name: "META-INF/versions/17/p/OnlyV17.class".to_string(),
                        data: v17_only.clone(),
                        deflate: false,
                        use_zip64: false,
                    },
                ],
                false,
            );
            let (classes, skipped) = scan_jar_class_entries(&jar, "bad-mr.jar", Some(21)).unwrap();
            assert_eq!(classes.len(), 1);
            assert_eq!(classes[0].internal_name, "p/Target");
            assert_eq!(classes[0].bytes, base);
            assert_eq!(skipped, 2);
        }

        // Exact `"Multi-Release: TRUE"` activates multi-release scanning.
        let good_jar = build_synthetic_zip(
            &[
                ZipEntrySpec {
                    name: "META-INF/MANIFEST.MF".to_string(),
                    data: b"Manifest-Version: 1.0\r\nMulti-Release: TRUE\r\n".to_vec(),
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "p/Target.class".to_string(),
                    data: base,
                    deflate: false,
                    use_zip64: false,
                },
                ZipEntrySpec {
                    name: "META-INF/versions/17/p/Target.class".to_string(),
                    data: v17.clone(),
                    deflate: false,
                    use_zip64: false,
                },
            ],
            false,
        );
        let (good_classes, _) = scan_jar_class_entries(&good_jar, "good-mr.jar", Some(21)).unwrap();
        assert_eq!(good_classes.len(), 1);
        assert_eq!(good_classes[0].bytes, v17);
    }
}
