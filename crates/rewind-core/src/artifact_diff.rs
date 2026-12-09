use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

/// Maximum inflated payload size per entry (128 MiB) to guard against malformed/zip-bomb streams.
pub const MAX_INFLATE_BYTES: usize = 128 * 1024 * 1024;

const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute IEEE 802.3 CRC-32 (`0xEDB88320`) over `data`.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

fn sha256_prefixed(data: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(data)))
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u32,
    bit_cnt: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    fn ensure_bits(&mut self, n: u8) -> Result<()> {
        while self.bit_cnt < n {
            if self.pos >= self.data.len() {
                bail!("unexpected end of DEFLATE stream");
            }
            self.bit_buf |= u32::from(self.data[self.pos]) << self.bit_cnt;
            self.pos += 1;
            self.bit_cnt += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        debug_assert!(n <= 16);
        self.ensure_bits(n)?;
        let val = self.bit_buf & ((1u32 << n) - 1);
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    fn align_to_byte(&mut self) {
        let whole_bytes = (self.bit_cnt / 8) as usize;
        self.pos -= whole_bytes;
        self.bit_buf = 0;
        self.bit_cnt = 0;
    }

    fn read_u16_le_aligned(&mut self) -> Result<u16> {
        if self.pos + 2 > self.data.len() {
            bail!("unexpected end of stored DEFLATE block header");
        }
        let val = u16::from_le_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Ok(val)
    }

    fn read_slice_aligned(&mut self, len: usize) -> Result<&'a [u8]> {
        if self.pos + len > self.data.len() {
            bail!("unexpected end of stored DEFLATE block payload");
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }
}

const MAX_HUFFMAN_BITS: usize = 15;

struct HuffmanTable {
    counts: [u16; MAX_HUFFMAN_BITS + 1],
    symbols: Vec<u16>,
}

impl HuffmanTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; MAX_HUFFMAN_BITS + 1];
        for &len in lengths {
            let l = len as usize;
            if l > MAX_HUFFMAN_BITS {
                bail!("Huffman code length {l} exceeds {MAX_HUFFMAN_BITS}");
            }
            if l > 0 {
                counts[l] += 1;
            }
        }

        let mut left = 1i32;
        for count in counts.iter().skip(1) {
            left <<= 1;
            left -= i32::from(*count);
            if left < 0 {
                bail!("oversubscribed Huffman code lengths");
            }
        }

        let mut offsets = [0u16; MAX_HUFFMAN_BITS + 1];
        for len in 1..MAX_HUFFMAN_BITS {
            offsets[len + 1] = offsets[len] + counts[len];
        }

        let total: usize = counts.iter().skip(1).map(|&c| usize::from(c)).sum();
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let l = len as usize;
                let idx = offsets[l] as usize;
                offsets[l] += 1;
                symbols[idx] = sym as u16;
            }
        }

        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=MAX_HUFFMAN_BITS {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let sym_idx = (index + (code - first)) as usize;
                return Ok(self.symbols[sym_idx]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        bail!("invalid Huffman symbol in DEFLATE stream")
    }
}

fn fixed_huffman_tables() -> Result<(HuffmanTable, HuffmanTable)> {
    let mut lit_lengths = [0u8; 288];
    lit_lengths[..=143].fill(8);
    lit_lengths[144..=255].fill(9);
    lit_lengths[256..=279].fill(7);
    lit_lengths[280..=287].fill(8);
    let dist_lengths = [5u8; 32];
    Ok((
        HuffmanTable::from_lengths(&lit_lengths)?,
        HuffmanTable::from_lengths(&dist_lengths)?,
    ))
}

fn dynamic_huffman_tables(reader: &mut BitReader<'_>) -> Result<(HuffmanTable, HuffmanTable)> {
    const CODE_LEN_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        bail!("invalid dynamic DEFLATE header counts: hlit={hlit}, hdist={hdist}");
    }

    let mut cl_lengths = [0u8; 19];
    for &idx in CODE_LEN_ORDER.iter().take(hclen) {
        cl_lengths[idx] = reader.read_bits(3)? as u8;
    }
    let cl_table = HuffmanTable::from_lengths(&cl_lengths)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_table.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let Some(&prev) = lengths.last() else {
                    bail!("DEFLATE repeat code 16 with no preceding length");
                };
                let repeat = reader.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    bail!("DEFLATE code lengths exceed header total");
                }
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    bail!("DEFLATE zero repeat 17 exceeds header total");
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    bail!("DEFLATE zero repeat 18 exceeds header total");
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            other => bail!("invalid code length symbol {other}"),
        }
    }

    let lit_table = HuffmanTable::from_lengths(&lengths[..hlit])?;
    let dist_table = HuffmanTable::from_lengths(&lengths[hlit..])?;
    Ok((lit_table, dist_table))
}

fn inflate_huffman_block(
    reader: &mut BitReader<'_>,
    lit_table: &HuffmanTable,
    dist_table: &HuffmanTable,
    out: &mut Vec<u8>,
) -> Result<()> {
    const LEN_BASE: [usize; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [usize; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    loop {
        let sym = lit_table.decode(reader)?;
        if sym < 256 {
            if out.len() >= MAX_INFLATE_BYTES {
                bail!("inflated stream exceeds {MAX_INFLATE_BYTES} byte limit");
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let idx = (sym - 257) as usize;
            let len = LEN_BASE[idx] + reader.read_bits(LEN_EXTRA[idx])? as usize;
            let dsym = dist_table.decode(reader)? as usize;
            if dsym >= DIST_BASE.len() {
                bail!("invalid DEFLATE distance symbol {dsym}");
            }
            let dist = DIST_BASE[dsym] + reader.read_bits(DIST_EXTRA[dsym])? as usize;
            if dist == 0 || dist > out.len() {
                bail!("invalid DEFLATE backreference distance {dist} at output len {}", out.len());
            }
            if out.len() + len > MAX_INFLATE_BYTES {
                bail!("inflated stream exceeds {MAX_INFLATE_BYTES} byte limit");
            }
            for _ in 0..len {
                let b = out[out.len() - dist];
                out.push(b);
            }
        } else {
            bail!("invalid DEFLATE literal/length symbol {sym}");
        }
    }
}

/// Pure-Rust RFC 1951 raw DEFLATE decompressor (supports BTYPE 0, 1, and 2).
pub fn inflate_raw(input: &[u8]) -> Result<Vec<u8>> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::new();

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                reader.align_to_byte();
                let len = reader.read_u16_le_aligned()? as usize;
                let nlen = reader.read_u16_le_aligned()?;
                if (len as u16) != !nlen {
                    bail!("stored DEFLATE block length mismatch (len={len}, nlen={nlen})");
                }
                if out.len() + len > MAX_INFLATE_BYTES {
                    bail!("inflated stream exceeds {MAX_INFLATE_BYTES} byte limit");
                }
                let slice = reader.read_slice_aligned(len)?;
                out.extend_from_slice(slice);
            }
            1 => {
                let (lit, dist) = fixed_huffman_tables()?;
                inflate_huffman_block(&mut reader, &lit, &dist, &mut out)?;
            }
            2 => {
                let (lit, dist) = dynamic_huffman_tables(&mut reader)?;
                inflate_huffman_block(&mut reader, &lit, &dist, &mut out)?;
            }
            _ => bail!("reserved DEFLATE block type 3"),
        }

        if bfinal == 1 {
            break;
        }
    }

    Ok(out)
}

fn read_u16_le(data: &[u8], offset: usize) -> Result<u16> {
    let bytes: [u8; 2] = data
        .get(offset..offset + 2)
        .ok_or_else(|| anyhow::anyhow!("truncated u16 at offset {offset}"))?
        .try_into()?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], offset: usize) -> Result<u32> {
    let bytes: [u8; 4] = data
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow::anyhow!("truncated u32 at offset {offset}"))?
        .try_into()?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(data: &[u8], offset: usize) -> Result<u64> {
    let bytes: [u8; 8] = data
        .get(offset..offset + 8)
        .ok_or_else(|| anyhow::anyhow!("truncated u64 at offset {offset}"))?
        .try_into()?;
    Ok(u64::from_le_bytes(bytes))
}

/// Format MS-DOS date and time fields into `YYYY-MM-DD HH:MM:SS`.
pub fn format_dos_timestamp(dos_date: u16, dos_time: u16) -> String {
    let year = 1980 + u32::from((dos_date >> 9) & 0x7f);
    let month = u32::from((dos_date >> 5) & 0x0f);
    let day = u32::from(dos_date & 0x1f);
    let hour = u32::from((dos_time >> 11) & 0x1f);
    let minute = u32::from((dos_time >> 5) & 0x3f);
    let second = u32::from(dos_time & 0x1f) * 2;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Metadata and content digest extracted for a single ZIP/JAR/WHL central directory entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ZipEntryInfo {
    pub index: usize,
    pub name: String,
    pub compression_method: u16,
    pub dos_time: u16,
    pub dos_date: u16,
    pub timestamp: String,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub external_attr: u32,
    pub extra_field: Vec<u8>,
    pub compressed_sha256: String,
    pub content_sha256: Option<String>,
}

fn find_eocd_offset(data: &[u8]) -> Result<usize> {
    if data.len() < 22 {
        bail!("file too small to be a ZIP archive ({} bytes)", data.len());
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

/// Parse a raw ZIP/JAR/WHL archive from bytes and compute content/compressed digests.
pub fn parse_zip_entries(data: &[u8]) -> Result<Vec<ZipEntryInfo>> {
    let eocd_off = find_eocd_offset(data)?;
    let mut total_entries = u64::from(read_u16_le(data, eocd_off + 10)?);
    let mut cd_size = u64::from(read_u32_le(data, eocd_off + 12)?);
    let mut cd_offset = u64::from(read_u32_le(data, eocd_off + 16)?);

    // Check for ZIP64 End of Central Directory Locator right before EOCD.
    if eocd_off >= 20 && read_u32_le(data, eocd_off - 20)? == ZIP64_EOCD_LOCATOR_SIG {
        let z64_off = read_u64_le(data, eocd_off - 12)? as usize;
        if z64_off + 56 <= data.len() && read_u32_le(data, z64_off)? == ZIP64_EOCD_SIG {
            if total_entries == u64::from(u16::MAX) {
                total_entries = read_u64_le(data, z64_off + 32)?;
            }
            if cd_size == u64::from(u32::MAX) {
                cd_size = read_u64_le(data, z64_off + 40)?;
            }
            if cd_offset == u64::from(u32::MAX) {
                cd_offset = read_u64_le(data, z64_off + 48)?;
            }
        }
    }

    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .ok_or_else(|| anyhow::anyhow!("ZIP central directory size overflow"))?;
    if cd_end > data.len() {
        bail!(
            "ZIP central directory out of bounds ({cd_start}..{cd_end} > {})",
            data.len()
        );
    }

    let mut entries = Vec::with_capacity(total_entries as usize);
    let mut pos = cd_start;
    let mut idx = 0usize;

    while pos < cd_end {
        if pos + 46 > cd_end {
            bail!("truncated ZIP central directory header at {pos}");
        }
        if read_u32_le(data, pos)? != CD_SIG {
            bail!("invalid ZIP central directory signature at {pos}");
        }

        let compression_method = read_u16_le(data, pos + 10)?;
        let dos_time = read_u16_le(data, pos + 12)?;
        let dos_date = read_u16_le(data, pos + 14)?;
        let crc32 = read_u32_le(data, pos + 16)?;
        let mut compressed_size = u64::from(read_u32_le(data, pos + 20)?);
        let mut uncompressed_size = u64::from(read_u32_le(data, pos + 24)?);
        let name_len = read_u16_le(data, pos + 28)? as usize;
        let extra_len = read_u16_le(data, pos + 30)? as usize;
        let comment_len = read_u16_le(data, pos + 32)? as usize;
        let external_attr = read_u32_le(data, pos + 38)?;
        let mut local_header_offset = u64::from(read_u32_le(data, pos + 42)?);

        let name_start = pos + 46;
        let extra_start = name_start + name_len;
        let comment_start = extra_start + extra_len;
        let next_pos = comment_start + comment_len;
        if next_pos > cd_end {
            bail!("truncated ZIP central directory entry at {pos}");
        }

        let name = String::from_utf8_lossy(&data[name_start..extra_start]).into_owned();
        let extra_field = data[extra_start..comment_start].to_vec();
        apply_zip64_extra(
            &extra_field,
            &mut uncompressed_size,
            &mut compressed_size,
            &mut local_header_offset,
        );

        let lfh_off = local_header_offset as usize;
        if lfh_off + 30 > data.len() || read_u32_le(data, lfh_off)? != LFH_SIG {
            bail!("invalid ZIP local file header for '{name}' at {lfh_off}");
        }
        let lfh_name_len = read_u16_le(data, lfh_off + 26)? as usize;
        let lfh_extra_len = read_u16_le(data, lfh_off + 28)? as usize;
        let payload_start = lfh_off + 30 + lfh_name_len + lfh_extra_len;
        let payload_end = payload_start
            .checked_add(compressed_size as usize)
            .ok_or_else(|| anyhow::anyhow!("ZIP entry payload overflow for '{name}'"))?;
        if payload_end > data.len() {
            bail!("ZIP entry payload out of bounds for '{name}'");
        }

        let payload = &data[payload_start..payload_end];
        let compressed_sha256 = sha256_prefixed(payload);

        let content_sha256 = match compression_method {
            0 => {
                if payload.len() as u64 != uncompressed_size {
                    bail!(
                        "stored ZIP entry '{name}' size mismatch: payload={} header={uncompressed_size}",
                        payload.len()
                    );
                }
                let actual_crc = crc32_ieee(payload);
                if actual_crc != crc32 {
                    bail!(
                        "stored ZIP entry '{name}' CRC-32 mismatch: computed={actual_crc:#010x} header={crc32:#010x}"
                    );
                }
                Some(sha256_prefixed(payload))
            }
            8 => {
                let inflated = inflate_raw(payload)
                    .with_context(|| format!("failed to inflate ZIP entry '{name}'"))?;
                if inflated.len() as u64 != uncompressed_size {
                    bail!(
                        "deflated ZIP entry '{name}' size mismatch: inflated={} header={uncompressed_size}",
                        inflated.len()
                    );
                }
                let actual_crc = crc32_ieee(&inflated);
                if actual_crc != crc32 {
                    bail!(
                        "deflated ZIP entry '{name}' CRC-32 mismatch: computed={actual_crc:#010x} header={crc32:#010x}"
                    );
                }
                Some(sha256_prefixed(&inflated))
            }
            _ => None,
        };

        entries.push(ZipEntryInfo {
            index: idx,
            name,
            compression_method,
            dos_time,
            dos_date,
            timestamp: format_dos_timestamp(dos_date, dos_time),
            crc32,
            compressed_size,
            uncompressed_size,
            external_attr,
            extra_field,
            compressed_sha256,
            content_sha256,
        });

        pos = next_pos;
        idx += 1;
    }

    Ok(entries)
}

/// Top-level classification of differences between two build artifacts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactDiffKind {
    Identical,
    TimestampOnly,
    OrderOnly,
    MetadataOnly,
    ContentDiff,
}

impl std::fmt::Display for ArtifactDiffKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ArtifactDiffKind::Identical => "identical",
            ArtifactDiffKind::TimestampOnly => "timestamp_only",
            ArtifactDiffKind::OrderOnly => "order_only",
            ArtifactDiffKind::MetadataOnly => "metadata_only",
            ArtifactDiffKind::ContentDiff => "content_diff",
        };
        f.write_str(s)
    }
}

/// Category of an individual entry difference inside an artifact diff.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryDiffKind {
    OnlyInA,
    OnlyInB,
    ContentChanged,
    TimestampChanged,
    OrderChanged,
    MetadataChanged,
}

/// Structured difference for one archive entry or directory/file path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactEntryDiff {
    pub path: String,
    pub kind: EntryDiffKind,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256_a: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256_b: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_a: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_b: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_a: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_b: Option<usize>,
}

/// Full structured diff report comparing two files, archives, or directories.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactDiffReport {
    pub path_a: String,
    pub path_b: String,
    pub artifact_type: String,
    pub sha256_a: String,
    pub sha256_b: String,
    pub bytes_identical: bool,
    pub kind: ArtifactDiffKind,
    pub entries_a: usize,
    pub entries_b: usize,
    pub only_in_a: usize,
    pub only_in_b: usize,
    pub content_changed: usize,
    pub timestamp_changed: usize,
    pub order_changed: usize,
    pub metadata_changed: usize,
    pub total_diffs: usize,
    pub truncated: bool,
    pub entry_diffs: Vec<ArtifactEntryDiff>,
    pub summary: String,
}

fn has_zip_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06")
}

fn has_archive_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jar" | "whl" | "zip" | "war" | "ear"
    )
}

fn is_archive_bytes_or_ext(path: &Path, bytes: &[u8]) -> bool {
    has_zip_magic(bytes) || has_archive_extension(path)
}

/// Strip pure timestamp extra fields (Info-ZIP `0x5455` UT and NTFS `0x000A`) so timestamp-only
/// archives are not misclassified as general metadata diffs when timestamps are duplicated in extra data.
fn strip_timestamp_extra_fields(extra: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let size = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        if pos + 4 + size > extra.len() {
            out.extend_from_slice(&extra[pos..]);
            return out;
        }
        if tag != 0x5455 && tag != 0x000A {
            out.extend_from_slice(&extra[pos..pos + 4 + size]);
        }
        pos += 4 + size;
    }
    if pos < extra.len() {
        out.extend_from_slice(&extra[pos..]);
    }
    out
}

fn key_zip_entries(entries: &[ZipEntryInfo]) -> BTreeMap<(String, usize), &ZipEntryInfo> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut keyed = BTreeMap::new();
    for entry in entries {
        let count = seen.entry(entry.name.clone()).or_insert(0);
        keyed.insert((entry.name.clone(), *count), entry);
        *count += 1;
    }
    keyed
}

fn classify_diff_kind(
    only_in_a: usize,
    only_in_b: usize,
    content_changed: usize,
    timestamp_changed: usize,
    order_changed: usize,
    metadata_changed: usize,
) -> ArtifactDiffKind {
    if only_in_a > 0 || only_in_b > 0 || content_changed > 0 {
        ArtifactDiffKind::ContentDiff
    } else if metadata_changed > 0 || (timestamp_changed > 0 && order_changed > 0) {
        ArtifactDiffKind::MetadataOnly
    } else if timestamp_changed > 0 {
        ArtifactDiffKind::TimestampOnly
    } else if order_changed > 0 {
        ArtifactDiffKind::OrderOnly
    } else {
        ArtifactDiffKind::Identical
    }
}

fn format_summary(
    kind: ArtifactDiffKind,
    artifact_type: &str,
    only_in_a: usize,
    only_in_b: usize,
    content_changed: usize,
    timestamp_changed: usize,
    order_changed: usize,
    metadata_changed: usize,
) -> String {
    match kind {
        ArtifactDiffKind::Identical => format!("{artifact_type} artifacts are identical"),
        ArtifactDiffKind::TimestampOnly => format!(
            "{artifact_type} artifacts have identical contents; {timestamp_changed} entry timestamp(s) differ"
        ),
        ArtifactDiffKind::OrderOnly => format!(
            "{artifact_type} artifacts have identical contents and metadata; {order_changed} entry position(s) differ"
        ),
        ArtifactDiffKind::MetadataOnly => format!(
            "{artifact_type} artifacts have identical contents; metadata differs (metadata={metadata_changed}, timestamps={timestamp_changed}, order={order_changed})"
        ),
        ArtifactDiffKind::ContentDiff => format!(
            "{artifact_type} artifacts differ in content (only_in_a={only_in_a}, only_in_b={only_in_b}, content_changed={content_changed}, metadata={metadata_changed}, timestamps={timestamp_changed}, order={order_changed})"
        ),
    }
}

fn diff_archive_bytes(
    path_a: &str,
    bytes_a: &[u8],
    path_b: &str,
    bytes_b: &[u8],
    max_entries: usize,
) -> Result<ArtifactDiffReport> {
    let sha256_a = sha256_prefixed(bytes_a);
    let sha256_b = sha256_prefixed(bytes_b);
    let bytes_identical = bytes_a == bytes_b;

    let entries_a = parse_zip_entries(bytes_a)
        .with_context(|| format!("failed to parse ZIP/JAR archive '{path_a}'"))?;
    let entries_b = parse_zip_entries(bytes_b)
        .with_context(|| format!("failed to parse ZIP/JAR archive '{path_b}'"))?;

    let map_a = key_zip_entries(&entries_a);
    let map_b = key_zip_entries(&entries_b);
    let all_keys: BTreeSet<(String, usize)> =
        map_a.keys().chain(map_b.keys()).cloned().collect();

    let mut diffs = Vec::new();
    let mut only_in_a = 0usize;
    let mut only_in_b = 0usize;
    let mut content_changed = 0usize;
    let mut timestamp_changed = 0usize;
    let mut order_changed = 0usize;
    let mut metadata_changed = 0usize;

    for key in all_keys {
        match (map_a.get(&key), map_b.get(&key)) {
            (Some(ea), None) => {
                only_in_a += 1;
                diffs.push(ArtifactEntryDiff {
                    path: ea.name.clone(),
                    kind: EntryDiffKind::OnlyInA,
                    detail: format!("only in A (size={} bytes)", ea.uncompressed_size),
                    sha256_a: ea.content_sha256.clone().or_else(|| Some(ea.compressed_sha256.clone())),
                    sha256_b: None,
                    timestamp_a: Some(ea.timestamp.clone()),
                    timestamp_b: None,
                    index_a: Some(ea.index),
                    index_b: None,
                });
            }
            (None, Some(eb)) => {
                only_in_b += 1;
                diffs.push(ArtifactEntryDiff {
                    path: eb.name.clone(),
                    kind: EntryDiffKind::OnlyInB,
                    detail: format!("only in B (size={} bytes)", eb.uncompressed_size),
                    sha256_a: None,
                    sha256_b: eb.content_sha256.clone().or_else(|| Some(eb.compressed_sha256.clone())),
                    timestamp_a: None,
                    timestamp_b: Some(eb.timestamp.clone()),
                    index_a: None,
                    index_b: Some(eb.index),
                });
            }
            (Some(ea), Some(eb)) => {
                let same_content = match (&ea.content_sha256, &eb.content_sha256) {
                    (Some(ha), Some(hb)) => ha == hb,
                    _ => {
                        ea.crc32 == eb.crc32
                            && ea.uncompressed_size == eb.uncompressed_size
                            && ea.compressed_sha256 == eb.compressed_sha256
                    }
                };

                if !same_content {
                    content_changed += 1;
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::ContentChanged,
                        detail: format!(
                            "uncompressed content differs ({} vs {} bytes, crc {:#010x} vs {:#010x})",
                            ea.uncompressed_size, eb.uncompressed_size, ea.crc32, eb.crc32
                        ),
                        sha256_a: ea.content_sha256.clone().or_else(|| Some(ea.compressed_sha256.clone())),
                        sha256_b: eb.content_sha256.clone().or_else(|| Some(eb.compressed_sha256.clone())),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(ea.index),
                        index_b: Some(eb.index),
                    });
                    continue;
                }

                let extra_a = strip_timestamp_extra_fields(&ea.extra_field);
                let extra_b = strip_timestamp_extra_fields(&eb.extra_field);
                let meta_differs = ea.external_attr != eb.external_attr
                    || ea.compression_method != eb.compression_method
                    || extra_a != extra_b;

                if meta_differs {
                    metadata_changed += 1;
                    let mut reasons = Vec::new();
                    if ea.external_attr != eb.external_attr {
                        reasons.push(format!(
                            "external_attr={:#010x}->{:#010x}",
                            ea.external_attr, eb.external_attr
                        ));
                    }
                    if ea.compression_method != eb.compression_method {
                        reasons.push(format!(
                            "compression={}->{}",
                            ea.compression_method, eb.compression_method
                        ));
                    }
                    if extra_a != extra_b {
                        reasons.push(format!(
                            "extra_field={}B->{}B",
                            extra_a.len(),
                            extra_b.len()
                        ));
                    }
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::MetadataChanged,
                        detail: reasons.join(", "),
                        sha256_a: ea.content_sha256.clone(),
                        sha256_b: eb.content_sha256.clone(),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(ea.index),
                        index_b: Some(eb.index),
                    });
                }

                if ea.dos_time != eb.dos_time || ea.dos_date != eb.dos_date {
                    timestamp_changed += 1;
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::TimestampChanged,
                        detail: format!("timestamp {} -> {}", ea.timestamp, eb.timestamp),
                        sha256_a: ea.content_sha256.clone(),
                        sha256_b: eb.content_sha256.clone(),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(ea.index),
                        index_b: Some(eb.index),
                    });
                }

                if ea.index != eb.index {
                    order_changed += 1;
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::OrderChanged,
                        detail: format!("entry index {} -> {}", ea.index, eb.index),
                        sha256_a: ea.content_sha256.clone(),
                        sha256_b: eb.content_sha256.clone(),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(ea.index),
                        index_b: Some(eb.index),
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }

    let kind = classify_diff_kind(
        only_in_a,
        only_in_b,
        content_changed,
        timestamp_changed,
        order_changed,
        metadata_changed,
    );
    let total_diffs = diffs.len();
    let truncated = total_diffs > max_entries;
    if truncated {
        diffs.truncate(max_entries);
    }

    let summary = format_summary(
        kind,
        "archive",
        only_in_a,
        only_in_b,
        content_changed,
        timestamp_changed,
        order_changed,
        metadata_changed,
    );

    Ok(ArtifactDiffReport {
        path_a: path_a.to_string(),
        path_b: path_b.to_string(),
        artifact_type: "archive".to_string(),
        sha256_a,
        sha256_b,
        bytes_identical,
        kind,
        entries_a: entries_a.len(),
        entries_b: entries_b.len(),
        only_in_a,
        only_in_b,
        content_changed,
        timestamp_changed,
        order_changed,
        metadata_changed,
        total_diffs,
        truncated,
        entry_diffs: diffs,
        summary,
    })
}

fn describe_file_diff(bytes_a: &[u8], bytes_b: &[u8]) -> String {
    let first_diff = bytes_a
        .iter()
        .zip(bytes_b.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| bytes_a.len().min(bytes_b.len()));

    let line_note = if std::str::from_utf8(bytes_a).is_ok() && std::str::from_utf8(bytes_b).is_ok() {
        let line = bytes_a[..first_diff]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1;
        format!(", line {line}")
    } else {
        String::new()
    };

    format!(
        "size {} vs {} bytes; first difference at byte offset {first_diff}{line_note}",
        bytes_a.len(),
        bytes_b.len()
    )
}

fn diff_regular_files(
    path_a: &Path,
    bytes_a: &[u8],
    path_b: &Path,
    bytes_b: &[u8],
    max_entries: usize,
) -> ArtifactDiffReport {
    let sha256_a = sha256_prefixed(bytes_a);
    let sha256_b = sha256_prefixed(bytes_b);
    let bytes_identical = bytes_a == bytes_b;

    let (kind, content_changed, mut diffs) = if bytes_identical {
        (ArtifactDiffKind::Identical, 0, Vec::new())
    } else {
        let rel = path_a
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path_a.to_string_lossy().into_owned());
        (
            ArtifactDiffKind::ContentDiff,
            1,
            vec![ArtifactEntryDiff {
                path: rel,
                kind: EntryDiffKind::ContentChanged,
                detail: describe_file_diff(bytes_a, bytes_b),
                sha256_a: Some(sha256_a.clone()),
                sha256_b: Some(sha256_b.clone()),
                timestamp_a: None,
                timestamp_b: None,
                index_a: None,
                index_b: None,
            }],
        )
    };

    let total_diffs = diffs.len();
    let truncated = total_diffs > max_entries;
    if truncated {
        diffs.truncate(max_entries);
    }

    let summary = format_summary(kind, "file", 0, 0, content_changed, 0, 0, 0);

    ArtifactDiffReport {
        path_a: path_a.to_string_lossy().into_owned(),
        path_b: path_b.to_string_lossy().into_owned(),
        artifact_type: "file".to_string(),
        sha256_a,
        sha256_b,
        bytes_identical,
        kind,
        entries_a: 1,
        entries_b: 1,
        only_in_a: 0,
        only_in_b: 0,
        content_changed,
        timestamp_changed: 0,
        order_changed: 0,
        metadata_changed: 0,
        total_diffs,
        truncated,
        entry_diffs: diffs,
        summary,
    }
}

fn collect_directory_files(root: &Path) -> Result<(BTreeMap<String, (std::path::PathBuf, String)>, String)> {
    let mut files = BTreeMap::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.with_context(|| format!("failed walking '{}'", root.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .with_context(|| format!("failed stripping prefix '{}'", root.display()))?;
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        let bytes = fs::read(entry.path())
            .with_context(|| format!("failed to read '{}'", entry.path().display()))?;
        let digest = sha256_prefixed(&bytes);
        files.insert(rel_posix, (entry.path().to_path_buf(), digest));
    }

    let mut tree_hasher = Sha256::new();
    for (rel, (_, digest)) in &files {
        tree_hasher.update(rel.as_bytes());
        tree_hasher.update(b"\0");
        tree_hasher.update(digest.as_bytes());
        tree_hasher.update(b"\n");
    }
    let tree_sha = format!("sha256:{}", hex::encode(tree_hasher.finalize()));
    Ok((files, tree_sha))
}

fn diff_directories(
    path_a: &Path,
    path_b: &Path,
    max_entries: usize,
) -> Result<ArtifactDiffReport> {
    let (files_a, sha256_a) = collect_directory_files(path_a)?;
    let (files_b, sha256_b) = collect_directory_files(path_b)?;

    let all_paths: BTreeSet<String> = files_a.keys().chain(files_b.keys()).cloned().collect();

    let mut diffs = Vec::new();
    let mut only_in_a = 0usize;
    let mut only_in_b = 0usize;
    let mut content_changed = 0usize;
    let mut timestamp_changed = 0usize;
    let mut order_changed = 0usize;
    let mut metadata_changed = 0usize;

    for rel in all_paths {
        match (files_a.get(&rel), files_b.get(&rel)) {
            (Some((full_a, ha)), None) => {
                only_in_a += 1;
                let size = fs::metadata(full_a).map(|m| m.len()).unwrap_or(0);
                diffs.push(ArtifactEntryDiff {
                    path: rel,
                    kind: EntryDiffKind::OnlyInA,
                    detail: format!("only in A (size={size} bytes)"),
                    sha256_a: Some(ha.clone()),
                    sha256_b: None,
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                });
            }
            (None, Some((full_b, hb))) => {
                only_in_b += 1;
                let size = fs::metadata(full_b).map(|m| m.len()).unwrap_or(0);
                diffs.push(ArtifactEntryDiff {
                    path: rel,
                    kind: EntryDiffKind::OnlyInB,
                    detail: format!("only in B (size={size} bytes)"),
                    sha256_a: None,
                    sha256_b: Some(hb.clone()),
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                });
            }
            (Some((full_a, ha)), Some((full_b, hb))) => {
                if ha == hb {
                    continue;
                }
                let bytes_a = fs::read(full_a)
                    .with_context(|| format!("failed to read '{}'", full_a.display()))?;
                let bytes_b = fs::read(full_b)
                    .with_context(|| format!("failed to read '{}'", full_b.display()))?;

                if is_archive_bytes_or_ext(full_a, &bytes_a)
                    && is_archive_bytes_or_ext(full_b, &bytes_b)
                {
                    let sub = diff_archive_bytes(
                        &full_a.to_string_lossy(),
                        &bytes_a,
                        &full_b.to_string_lossy(),
                        &bytes_b,
                        usize::MAX,
                    )?;
                    only_in_a += sub.only_in_a;
                    only_in_b += sub.only_in_b;
                    content_changed += sub.content_changed;
                    timestamp_changed += sub.timestamp_changed;
                    order_changed += sub.order_changed;
                    metadata_changed += sub.metadata_changed;
                    for mut d in sub.entry_diffs {
                        d.path = format!("{rel}!/ {}", d.path).replace("!/ ", "!/");
                        diffs.push(d);
                    }
                } else {
                    content_changed += 1;
                    diffs.push(ArtifactEntryDiff {
                        path: rel,
                        kind: EntryDiffKind::ContentChanged,
                        detail: describe_file_diff(&bytes_a, &bytes_b),
                        sha256_a: Some(ha.clone()),
                        sha256_b: Some(hb.clone()),
                        timestamp_a: None,
                        timestamp_b: None,
                        index_a: None,
                        index_b: None,
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }

    let kind = classify_diff_kind(
        only_in_a,
        only_in_b,
        content_changed,
        timestamp_changed,
        order_changed,
        metadata_changed,
    );
    let bytes_identical = kind == ArtifactDiffKind::Identical && sha256_a == sha256_b;
    let total_diffs = diffs.len();
    let truncated = total_diffs > max_entries;
    if truncated {
        diffs.truncate(max_entries);
    }

    let summary = format_summary(
        kind,
        "directory",
        only_in_a,
        only_in_b,
        content_changed,
        timestamp_changed,
        order_changed,
        metadata_changed,
    );

    Ok(ArtifactDiffReport {
        path_a: path_a.to_string_lossy().into_owned(),
        path_b: path_b.to_string_lossy().into_owned(),
        artifact_type: "directory".to_string(),
        sha256_a,
        sha256_b,
        bytes_identical,
        kind,
        entries_a: files_a.len(),
        entries_b: files_b.len(),
        only_in_a,
        only_in_b,
        content_changed,
        timestamp_changed,
        order_changed,
        metadata_changed,
        total_diffs,
        truncated,
        entry_diffs: diffs,
        summary,
    })
}

/// Compare two artifacts (ZIP/JAR/WHL archives, regular files, or directories) and classify
/// whether differences are byte-identical, timestamp-only, order-only, metadata-only, or content diffs.
pub fn diff_artifacts(
    path_a: &Path,
    path_b: &Path,
    max_entries: usize,
) -> Result<ArtifactDiffReport> {
    if !path_a.exists() {
        bail!("artifact A does not exist: '{}'", path_a.display());
    }
    if !path_b.exists() {
        bail!("artifact B does not exist: '{}'", path_b.display());
    }

    let dir_a = path_a.is_dir();
    let dir_b = path_b.is_dir();
    if dir_a != dir_b {
        bail!(
            "cannot compare directory against file: '{}' vs '{}'",
            path_a.display(),
            path_b.display()
        );
    }

    if dir_a {
        return diff_directories(path_a, path_b, max_entries);
    }

    let bytes_a = fs::read(path_a)
        .with_context(|| format!("failed to read '{}'", path_a.display()))?;
    let bytes_b = fs::read(path_b)
        .with_context(|| format!("failed to read '{}'", path_b.display()))?;

    if is_archive_bytes_or_ext(path_a, &bytes_a) && is_archive_bytes_or_ext(path_b, &bytes_b) {
        diff_archive_bytes(
            &path_a.to_string_lossy(),
            &bytes_a,
            &path_b.to_string_lossy(),
            &bytes_b,
            max_entries,
        )
    } else {
        Ok(diff_regular_files(
            path_a,
            &bytes_a,
            path_b,
            &bytes_b,
            max_entries,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[derive(Clone, Copy)]
    struct ZipSpec<'a> {
        name: &'a str,
        data: &'a [u8],
        dos_time: u16,
        dos_date: u16,
        external_attr: u32,
        deflate: bool,
    }

    /// Encode bytes as a valid RFC 1951 DEFLATE stream using BTYPE 01 (fixed Huffman).
    fn deflate_fixed_huffman(input: &[u8]) -> Vec<u8> {
        struct BitWriter {
            bytes: Vec<u8>,
            cur: u8,
            bits: u8,
        }
        impl BitWriter {
            fn new() -> Self {
                Self {
                    bytes: Vec::new(),
                    cur: 0,
                    bits: 0,
                }
            }
            fn push_lsb(&mut self, val: u32, n: u8) {
                for i in 0..n {
                    let bit = ((val >> i) & 1) as u8;
                    self.cur |= bit << self.bits;
                    self.bits += 1;
                    if self.bits == 8 {
                        self.bytes.push(self.cur);
                        self.cur = 0;
                        self.bits = 0;
                    }
                }
            }
            fn push_msb(&mut self, val: u32, n: u8) {
                for i in (0..n).rev() {
                    let bit = ((val >> i) & 1) as u8;
                    self.cur |= bit << self.bits;
                    self.bits += 1;
                    if self.bits == 8 {
                        self.bytes.push(self.cur);
                        self.cur = 0;
                        self.bits = 0;
                    }
                }
            }
            fn finish(mut self) -> Vec<u8> {
                if self.bits > 0 {
                    self.bytes.push(self.cur);
                }
                self.bytes
            }
        }

        let mut bw = BitWriter::new();
        bw.push_lsb(1, 1); // BFINAL = 1
        bw.push_lsb(1, 2); // BTYPE = 01 (fixed Huffman)

        for &b in input {
            let sym = u32::from(b);
            if sym <= 143 {
                bw.push_msb(0b0011_0000 + sym, 8);
            } else {
                bw.push_msb(0b11001_0000 + (sym - 144), 9);
            }
        }
        bw.push_msb(0, 7); // End-of-block symbol 256 -> 7-bit code 0000000
        bw.finish()
    }

    fn build_zip(specs: &[ZipSpec<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for spec in specs {
            let crc = crc32_ieee(spec.data);
            let (method, payload) = if spec.deflate {
                (8u16, deflate_fixed_huffman(spec.data))
            } else {
                (0u16, spec.data.to_vec())
            };
            let lfh_offset = out.len() as u32;
            let name_bytes = spec.name.as_bytes();

            // Local File Header
            out.extend_from_slice(&LFH_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&spec.dos_time.to_le_bytes());
            out.extend_from_slice(&spec.dos_date.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central Directory Header
            cd.extend_from_slice(&CD_SIG.to_le_bytes());
            cd.extend_from_slice(&0x031Eu16.to_le_bytes()); // version made by (Unix)
            cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&spec.dos_time.to_le_bytes());
            cd.extend_from_slice(&spec.dos_date.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk number
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            cd.extend_from_slice(&spec.external_attr.to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        // End of Central Directory
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
        out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn crc32_and_inflate_stored_and_fixed_huffman_work() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);

        // Stored block: BFINAL=1, BTYPE=00, LEN=5, NLEN=!5, "hello"
        let stored = [0x01u8, 0x05, 0x00, 0xFA, 0xFF, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate_raw(&stored).unwrap(), b"hello");

        // Fixed Huffman block
        let msg = b"Hello, deterministic Rewind world!\xFF\x80\x00";
        let compressed = deflate_fixed_huffman(msg);
        assert_eq!(inflate_raw(&compressed).unwrap(), msg);
    }

    #[test]
    fn inflate_dynamic_huffman_and_rle_backreference() {
        // Hand-crafted valid dynamic Huffman stream encoding "ABABAB":
        // HLIT=257 (0), HDIST=1 (0), HCLEN=4 (0 -> CL order 16,17,18,0 -> only sym 0 gets length 1? Wait:
        // let's build a minimal dynamic block via bit writer where sym 'A'(65) and 'B'(66) and EOB(256)
        // share lengths in a valid tree, OR use RLE backreference in fixed Huffman!
        // First verify fixed Huffman with literal + match backreference (length=4, dist=2 -> "ABABAB"):
        struct Bw(Vec<u8>, u8, u8);
        impl Bw {
            fn lsb(&mut self, v: u32, n: u8) {
                for i in 0..n {
                    let bit = ((v >> i) & 1) as u8;
                    self.1 |= bit << self.2;
                    self.2 += 1;
                    if self.2 == 8 {
                        self.0.push(self.1);
                        self.1 = 0;
                        self.2 = 0;
                    }
                }
            }
            fn msb(&mut self, v: u32, n: u8) {
                for i in (0..n).rev() {
                    let bit = ((v >> i) & 1) as u8;
                    self.1 |= bit << self.2;
                    self.2 += 1;
                    if self.2 == 8 {
                        self.0.push(self.1);
                        self.1 = 0;
                        self.2 = 0;
                    }
                }
            }
            fn done(mut self) -> Vec<u8> {
                if self.2 > 0 {
                    self.0.push(self.1);
                }
                self.0
            }
        }
        let mut bw = Bw(Vec::new(), 0, 0);
        bw.lsb(1, 1); // BFINAL=1
        bw.lsb(1, 2); // BTYPE=01 (fixed)
        bw.msb(0b0011_0000 + u32::from(b'A'), 8);
        bw.msb(0b0011_0000 + u32::from(b'B'), 8);
        bw.msb(1, 7); // sym 257 (length 3) -> code 0000001
        bw.msb(1, 5); // dist sym 1 (dist 2) -> code 00001
        bw.msb(0, 7); // EOB (256)
        assert_eq!(inflate_raw(&bw.done()).unwrap(), b"ABABA");

        // Dynamic Huffman block (BTYPE=10) encoding "AA":
        // Use cl symbols: sym 0 (len=2), sym 16 (len=2), sym 17 (len=2), sym 18 (len=2) -> HCLEN=4 (0..4)
        //Wait: 16,17,18,0 are the first 4 in CODE_LEN_ORDER! If all 4 have code length 2, Kraft sum = 4*(1/4)=1!
        // Their 2-bit codes: 16->00, 17->01, 18->10, 0->11 (wait: sorted by symbol: 0->00, 16->01, 17->10, 18->11!).
        // Then encode 258 litlen lengths (HLIT=258 => hlit_bits=1):
        //   0..64 (65 zeros): 18 with extra=65-11=54 (7 bits)
        //   65 ('A'): code length 1? Wait: we only have 0..15 in cl, wait code length '1' isn't in the first 4 of CODE_LEN_ORDER!
        //   Instead use HCLEN=19 (hclen_bits=15): write 3-bit code length 2 for symbols {0, 1, 17, 18} and 0 for the rest!
        //   Canonical 2-bit codes for {0, 1, 17, 18}: 0->00, 1->01, 17->10, 18->11.
        //   Litlen (HLIT=257):
        //     0..65 (65 zeros): sym 18 (11) + 54 (7b)
        //     65 ('A'): sym 1 (01) => length 1
        //     66..256 (190 zeros): sym 18 (11) + 127 (7b, gives 138 zeros) + sym 18 (11) + 41 (7b, gives 52 zeros) -> 138+52=190!
        //     256 (EOB): sym 1 (01) => length 1
        //   Dist (HDIST=1): 1 zero: sym 0 (00)
        //   Litlen canonical 1-bit codes: 65 ('A')->0, 256 (EOB)->1!
        let mut dbw = Bw(Vec::new(), 0, 0);
        dbw.lsb(1, 1); // BFINAL=1
        dbw.lsb(2, 2); // BTYPE=10 (dynamic)
        dbw.lsb(0, 5); // HLIT = 257
        dbw.lsb(0, 5); // HDIST = 1
        dbw.lsb(15, 4); // HCLEN = 19
        // CODE_LEN_ORDER: [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15]
        let mut cl_ordered = [0u32; 19];
        cl_ordered[1] = 2; // sym 17
        cl_ordered[2] = 2; // sym 18
        cl_ordered[3] = 2; // sym 0
        cl_ordered[17] = 2; // sym 1
        for len in cl_ordered {
            dbw.lsb(len, 3);
        }
        // 65 zeros via sym 18 (code 11) + 54
        dbw.msb(0b11, 2);
        dbw.lsb(54, 7);
        // sym 65 length 1 via sym 1 (code 01)
        dbw.msb(0b01, 2);
        // 138 zeros via sym 18 (code 11) + 127
        dbw.msb(0b11, 2);
        dbw.lsb(127, 7);
        // 52 zeros via sym 18 (code 11) + 41
        dbw.msb(0b11, 2);
        dbw.lsb(41, 7);
        // sym 256 length 1 via sym 1 (code 01)
        dbw.msb(0b01, 2);
        // 1 dist length 0 via sym 0 (code 00)
        dbw.msb(0b00, 2);
        // Data: 'A', 'A', EOB
        dbw.msb(0, 1);
        dbw.msb(0, 1);
        dbw.msb(1, 1);
        assert_eq!(inflate_raw(&dbw.done()).unwrap(), b"AA");
    }

    #[test]
    fn diff_archives_classifies_identical_timestamp_order_metadata_and_content() {
        let dir = tempdir().unwrap();

        let base = vec![
            ZipSpec {
                name: "META-INF/MANIFEST.MF",
                data: b"Manifest-Version: 1.0\n",
                dos_time: 0x0800,
                dos_date: 0x5821,
                external_attr: 0o100644 << 16,
                deflate: true,
            },
            ZipSpec {
                name: "app/Main.class",
                data: b"\xCA\xFE\xBA\xBEhello-bytecode",
                dos_time: 0x0800,
                dos_date: 0x5821,
                external_attr: 0o100644 << 16,
                deflate: true,
            },
        ];

        let jar_a = dir.path().join("a.jar");
        let jar_same = dir.path().join("same.jar");
        let jar_ts = dir.path().join("ts.jar");
        let jar_order = dir.path().join("order.jar");
        let jar_meta = dir.path().join("meta.jar");
        let jar_content = dir.path().join("content.jar");

        fs::write(&jar_a, build_zip(&base)).unwrap();
        fs::write(&jar_same, build_zip(&base)).unwrap();

        let ts_specs = vec![
            ZipSpec {
                dos_time: 0x1000,
                ..base[0]
            },
            base[1],
        ];
        fs::write(&jar_ts, build_zip(&ts_specs)).unwrap();

        let order_specs = vec![base[1], base[0]];
        fs::write(&jar_order, build_zip(&order_specs)).unwrap();

        let meta_specs = vec![
            ZipSpec {
                external_attr: 0o100755 << 16,
                deflate: false, // stored vs deflated with identical uncompressed content
                ..base[0]
            },
            base[1],
        ];
        fs::write(&jar_meta, build_zip(&meta_specs)).unwrap();

        let content_specs = vec![
            base[0],
            ZipSpec {
                data: b"\xCA\xFE\xBA\xBEmodified-bytecode",
                ..base[1]
            },
        ];
        fs::write(&jar_content, build_zip(&content_specs)).unwrap();

        let r_ident = diff_artifacts(&jar_a, &jar_same, 50).unwrap();
        assert_eq!(r_ident.kind, ArtifactDiffKind::Identical);
        assert!(r_ident.bytes_identical);
        assert_eq!(r_ident.total_diffs, 0);

        let r_ts = diff_artifacts(&jar_a, &jar_ts, 50).unwrap();
        assert_eq!(r_ts.kind, ArtifactDiffKind::TimestampOnly);
        assert_eq!(r_ts.timestamp_changed, 1);
        assert_eq!(r_ts.content_changed, 0);

        let r_order = diff_artifacts(&jar_a, &jar_order, 50).unwrap();
        assert_eq!(r_order.kind, ArtifactDiffKind::OrderOnly);
        assert_eq!(r_order.order_changed, 2);
        assert_eq!(r_order.content_changed, 0);

        let r_meta = diff_artifacts(&jar_a, &jar_meta, 50).unwrap();
        assert_eq!(r_meta.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(r_meta.metadata_changed, 1);
        assert_eq!(r_meta.content_changed, 0);

        let r_content = diff_artifacts(&jar_a, &jar_content, 50).unwrap();
        assert_eq!(r_content.kind, ArtifactDiffKind::ContentDiff);
        assert_eq!(r_content.content_changed, 1);
    }

    #[test]
    fn diff_regular_files_and_directories_with_nested_archives_and_truncation() {
        let dir = tempdir().unwrap();

        let f1 = dir.path().join("f1.txt");
        let f2 = dir.path().join("f2.txt");
        fs::write(&f1, "line1\nline2\n").unwrap();
        fs::write(&f2, "line1\nlineX\n").unwrap();

        let rf = diff_artifacts(&f1, &f2, 50).unwrap();
        assert_eq!(rf.kind, ArtifactDiffKind::ContentDiff);
        assert_eq!(rf.artifact_type, "file");
        assert_eq!(rf.content_changed, 1);
        assert!(rf.entry_diffs[0].detail.contains("line 2"));

        let d1 = dir.path().join("dir1");
        let d2 = dir.path().join("dir2");
        fs::create_dir_all(d1.join("libs")).unwrap();
        fs::create_dir_all(d2.join("libs")).unwrap();

        let s1 = [ZipSpec {
            name: "a.txt",
            data: b"same",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0,
            deflate: true,
        }];
        let s2 = [ZipSpec {
            dos_time: 0x1200,
            ..s1[0]
        }];
        fs::write(d1.join("libs/out.jar"), build_zip(&s1)).unwrap();
        fs::write(d2.join("libs/out.jar"), build_zip(&s2)).unwrap();

        let rd = diff_artifacts(&d1, &d2, 50).unwrap();
        assert_eq!(rd.artifact_type, "directory");
        assert_eq!(rd.kind, ArtifactDiffKind::TimestampOnly);
        assert_eq!(rd.timestamp_changed, 1);
        assert_eq!(rd.entry_diffs[0].path, "libs/out.jar!/a.txt");

        // Test truncation when max_entries = 1 and multiple diffs exist
        fs::write(d1.join("extra_a.txt"), b"onlyA").unwrap();
        fs::write(d2.join("extra_b.txt"), b"onlyB").unwrap();
        let rd_trunc = diff_artifacts(&d1, &d2, 1).unwrap();
        assert_eq!(rd_trunc.kind, ArtifactDiffKind::ContentDiff);
        assert_eq!(rd_trunc.total_diffs, 3);
        assert_eq!(rd_trunc.entry_diffs.len(), 1);
        assert!(rd_trunc.truncated);
    }
}
