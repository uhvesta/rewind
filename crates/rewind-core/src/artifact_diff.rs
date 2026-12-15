use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path};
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

fn parse_zip_entries_inner(data: &[u8], retain_data: bool) -> Result<Vec<(ZipEntryInfo, Vec<u8>)>> {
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

        let (content_sha256, entry_bytes) = match compression_method {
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
                let data_vec = if retain_data { payload.to_vec() } else { Vec::new() };
                (Some(sha256_prefixed(payload)), data_vec)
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
                let digest = sha256_prefixed(&inflated);
                let data_vec = if retain_data { inflated } else { Vec::new() };
                (Some(digest), data_vec)
            }
            _ => (None, Vec::new()),
        };

        entries.push((
            ZipEntryInfo {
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
            },
            entry_bytes,
        ));

        pos = next_pos;
        idx += 1;
    }

    Ok(entries)
}

/// Parse a raw ZIP/JAR/WHL archive from bytes and compute content/compressed digests.
pub fn parse_zip_entries(data: &[u8]) -> Result<Vec<ZipEntryInfo>> {
    Ok(parse_zip_entries_inner(data, false)?
        .into_iter()
        .map(|(info, _)| info)
        .collect())
}

/// Parse a raw ZIP/JAR/WHL archive from bytes and return both entry metadata and uncompressed bytes.
pub fn read_zip_entries_with_data(data: &[u8]) -> Result<Vec<(ZipEntryInfo, Vec<u8>)>> {
    parse_zip_entries_inner(data, true)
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

/// Fine-grained root-cause category for an individual artifact difference.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffCategory {
    EntryOrder,
    Timestamp,
    Permissions,
    EmbeddedAbsolutePath,
    EmbeddedHostnameOrUser,
    ReorderedLines,
    LambdaNumbering,
    ContentDiff,
}

/// Container-level cause of a byte difference between archives whose entries all match. Reported
/// under an existing [`DiffCategory`] (so CLI consumers that match on it keep compiling), with the
/// cause name as the detail prefix and a cause-specific remediation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContainerCause {
    /// Archive comment, header fields, flags, extra fields, compressed stream/level, prefix.
    Container,
    /// Extended-timestamp / NTFS extra fields only.
    Timestamp,
    /// No entry-level or container-level cause could be identified.
    Unexplained,
}

impl ContainerCause {
    fn label(self) -> &'static str {
        match self {
            ContainerCause::Container => "archive_container",
            ContainerCause::Timestamp => "timestamp",
            ContainerCause::Unexplained => "unexplained_byte_difference",
        }
    }

    fn category(self) -> DiffCategory {
        match self {
            ContainerCause::Timestamp => DiffCategory::Timestamp,
            ContainerCause::Container | ContainerCause::Unexplained => DiffCategory::ContentDiff,
        }
    }

    fn remediation(self) -> &'static str {
        match self {
            ContainerCause::Container => "Make the archiver deterministic at the container level: fixed archive comment, fixed compression level and deflater, no data descriptors or platform-specific extra fields (e.g., one archiving task/tool version for both builds).",
            ContainerCause::Timestamp => remediation_for_category(DiffCategory::Timestamp),
            ContainerCause::Unexplained => "The archives hold identical entries but their bytes differ for a reason Rewind could not identify; compare them with `cmp -l` or `zipinfo -v` and pin the archiving tool and its settings.",
        }
    }
}

/// Return a concise, actionable remediation recommendation for a [`DiffCategory`].
pub fn remediation_for_category(cat: DiffCategory) -> &'static str {
    match cat {
        DiffCategory::EntryOrder => {
            "Configure deterministic archive entry ordering (e.g., Gradle AbstractArchiveTask.isReproducibleFileOrder = true or sort entries before writing)."
        }
        DiffCategory::Timestamp => {
            "Disable or fix archive and property timestamps (e.g., Gradle isPreserveFileTimestamps = false, SOURCE_DATE_EPOCH, or strip Properties.store() date comments)."
        }
        DiffCategory::Permissions => {
            "Normalize file and directory permissions in archive tasks (e.g., Gradle filePermissions / dirPermissions or explicit umask)."
        }
        DiffCategory::EmbeddedAbsolutePath => {
            "Remove absolute host paths from generated outputs, manifests, and compiler flags (e.g., use relative paths or -ffile-prefix-map)."
        }
        DiffCategory::EmbeddedHostnameOrUser => {
            "Omit host-specific user and machine metadata (e.g., Built-By, Build-Host, user.name, and hostname properties)."
        }
        DiffCategory::ReorderedLines => {
            "Sort lines deterministically before writing generated text, service, or manifest files (e.g., BTreeSet instead of HashSet iteration)."
        }
        DiffCategory::LambdaNumbering => {
            "Stabilize synthetic lambda numbering by sorting compiler/processor inputs and avoiding nondeterministic code generation order."
        }
        DiffCategory::ContentDiff => {
            "Inspect the differing entry bytes and task inputs to identify the nondeterministic generator or build step."
        }
    }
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
    /// Primary (highest-severity) category; see `categories` for all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<DiffCategory>,
    /// Every category that applies to this entry (e.g. `timestamp` AND `embedded_absolute_path`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<DiffCategory>,
    /// Human-readable differing lines / key-value pairs for small UTF-8 text entries (e.g. MANIFEST.MF, .properties).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub text_diffs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_task: Option<String>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<DiffCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remediations: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub writer_attribution: BTreeMap<String, String>,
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

/// Strip Unix owner and timestamp extra fields (Info-ZIP `0x5455` UT and NTFS `0x000A`) so timestamp-only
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
        if !matches!(tag, 0x5455 | 0x5855 | 0x7855 | 0x7875 | 0x000A) {
            out.extend_from_slice(&extra[pos..pos + 4 + size]);
        }
        pos += 4 + size;
    }
    if pos < extra.len() {
        out.extend_from_slice(&extra[pos..]);
    }
    out
}

fn normalize_lambda_bytes(bytes: &[u8]) -> Vec<u8> {
    const MARKER: &[u8] = b"$$Lambda$";
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(MARKER) {
            let after_marker = i + MARKER.len();
            let mut j = after_marker;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > after_marker {
                out.extend_from_slice(MARKER);
                out.extend_from_slice(b"<N>");
                i = j;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn normalize_lambda_str(s: &str) -> String {
    let bytes = normalize_lambda_bytes(s.as_bytes());
    String::from_utf8_lossy(&bytes).into_owned()
}

fn has_lambda_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    const MARKER: &[u8] = b"$$Lambda$";
    bytes
        .windows(MARKER.len() + 1)
        .any(|w| w.starts_with(MARKER) && w[MARKER.len()].is_ascii_digit())
}

fn is_properties_date_comment(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix('#') else {
        return false;
    };
    let rest = rest.trim_start();
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 5 {
        return false;
    }
    let valid_day = matches!(
        tokens[0],
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    );
    let valid_month = matches!(
        tokens[1],
        "Jan"
            | "Feb"
            | "Mar"
            | "Apr"
            | "May"
            | "Jun"
            | "Jul"
            | "Aug"
            | "Sep"
            | "Oct"
            | "Nov"
            | "Dec"
    );
    let valid_dom = (1..=2).contains(&tokens[2].len())
        && tokens[2].bytes().all(|b| b.is_ascii_digit());
    let time_parts: Vec<&str> = tokens[3].split(':').collect();
    let valid_time = time_parts.len() == 3
        && time_parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()));
    let last = tokens[tokens.len() - 1];
    let valid_year = last.len() == 4 && last.bytes().all(|b| b.is_ascii_digit());
    valid_day && valid_month && valid_dom && valid_time && valid_year
}

fn is_timestamp_key_line(line: &str) -> bool {
    let trimmed = line.trim();
    let key = trimmed
        .split([':', '='])
        .next()
        .map(str::trim)
        .unwrap_or("");
    matches!(
        key.to_ascii_lowercase().as_str(),
        "built-date"
            | "build-date"
            | "build-date-utc"
            | "build-time"
            | "built-time"
            | "build-timestamp"
            | "built-timestamp"
            | "bnd-lastmodified"
            | "created-time"
            | "implementation-timestamp"
            | "last-modified"
    )
}

fn normalize_iso_timestamps(line: &str) -> (String, bool) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut found = false;
    while i < bytes.len() {
        // Match YYYY-MM-DD[T ]HH:MM:SS
        if i + 19 <= bytes.len()
            && bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && bytes[i + 4] == b'-'
            && bytes[i + 5..i + 7].iter().all(u8::is_ascii_digit)
            && bytes[i + 7] == b'-'
            && bytes[i + 8..i + 10].iter().all(u8::is_ascii_digit)
            && (bytes[i + 10] == b'T' || bytes[i + 10] == b' ')
            && bytes[i + 11..i + 13].iter().all(u8::is_ascii_digit)
            && bytes[i + 13] == b':'
            && bytes[i + 14..i + 16].iter().all(u8::is_ascii_digit)
            && bytes[i + 16] == b':'
            && bytes[i + 17..i + 19].iter().all(u8::is_ascii_digit)
        {
            found = true;
            let mut end = i + 19;
            if end < bytes.len() && bytes[end] == b'.' {
                end += 1;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
            }
            if end < bytes.len() && bytes[end] == b'Z' {
                end += 1;
            } else if end + 6 <= bytes.len()
                && (bytes[end] == b'+' || bytes[end] == b'-')
                && bytes[end + 1..end + 3].iter().all(u8::is_ascii_digit)
                && bytes[end + 3] == b':'
                && bytes[end + 4..end + 6].iter().all(u8::is_ascii_digit)
            {
                end += 6;
            }
            out.push_str("<ISO_TS>");
            i = end;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, found)
}

fn lines_differ_only_in_timestamps(text_a: &str, text_b: &str) -> bool {
    let lines_a: Vec<&str> = text_a.lines().collect();
    let lines_b: Vec<&str> = text_b.lines().collect();
    if lines_a.len() != lines_b.len() {
        return false;
    }
    let mut saw_diff = false;
    for (la, lb) in lines_a.iter().zip(lines_b.iter()) {
        if la == lb {
            continue;
        }
        saw_diff = true;
        if is_properties_date_comment(la) && is_properties_date_comment(lb) {
            continue;
        }
        if is_timestamp_key_line(la) && is_timestamp_key_line(lb) {
            let key_a = la.trim().split([':', '=']).next().map(str::trim);
            let key_b = lb.trim().split([':', '=']).next().map(str::trim);
            if key_a == key_b {
                continue;
            }
        }
        let (na, found_a) = normalize_iso_timestamps(la);
        let (nb, found_b) = normalize_iso_timestamps(lb);
        if found_a && found_b && na == nb {
            continue;
        }
        return false;
    }
    saw_diff
}

fn is_reordered_lines(text_a: &str, text_b: &str) -> bool {
    let mut lines_a: Vec<&str> = text_a.lines().collect();
    let mut lines_b: Vec<&str> = text_b.lines().collect();
    if lines_a.len() != lines_b.len() || lines_a.is_empty() || lines_a == lines_b {
        return false;
    }
    lines_a.sort_unstable();
    lines_b.sort_unstable();
    lines_a == lines_b
}

fn extract_printable_strings(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for &b in bytes {
        if (0x20..=0x7e).contains(&b) {
            cur.push(b);
        } else {
            if cur.len() >= 4 {
                if let Ok(s) = std::str::from_utf8(&cur) {
                    out.push(s.to_string());
                }
            }
            cur.clear();
        }
    }
    if cur.len() >= 4 {
        if let Ok(s) = std::str::from_utf8(&cur) {
            out.push(s.to_string());
        }
    }
    out
}

fn collect_differing_fragments(bytes_a: &[u8], bytes_b: &[u8]) -> Vec<String> {
    if let (Ok(ta), Ok(tb)) = (std::str::from_utf8(bytes_a), std::str::from_utf8(bytes_b)) {
        let set_a: BTreeSet<&str> = ta.lines().collect();
        let set_b: BTreeSet<&str> = tb.lines().collect();
        let mut frags = Vec::new();
        for line in ta.lines() {
            if !set_b.contains(line) {
                frags.push(line.to_string());
            }
        }
        for line in tb.lines() {
            if !set_a.contains(line) {
                frags.push(line.to_string());
            }
        }
        return frags;
    }
    let strings_a = extract_printable_strings(bytes_a);
    let strings_b = extract_printable_strings(bytes_b);
    let set_a: BTreeSet<&str> = strings_a.iter().map(String::as_str).collect();
    let set_b: BTreeSet<&str> = strings_b.iter().map(String::as_str).collect();
    let mut frags = Vec::new();
    for s in &strings_a {
        if !set_b.contains(s.as_str()) {
            frags.push(s.clone());
        }
    }
    for s in &strings_b {
        if !set_a.contains(s.as_str()) {
            frags.push(s.clone());
        }
    }
    frags
}

fn contains_token_with_boundary(haystack: &str, needle: &str) -> bool {
    if needle.len() < 3 {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0
            || !haystack[..abs]
                .chars()
                .next_back()
                .map(|c| c.is_ascii_alphanumeric() || c == '_')
                .unwrap_or(false);
        let after = abs + needle.len();
        let after_ok = after == haystack.len()
            || !haystack[after..]
                .chars()
                .next()
                .map(|c| c.is_ascii_alphanumeric() || c == '_')
                .unwrap_or(false);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn has_embedded_absolute_path(fragments: &[String]) -> bool {
    let home_env = std::env::var("HOME")
        .ok()
        .filter(|h| h.len() >= 4 && (h.starts_with('/') || h.contains(":\\")));
    let tmp_envs: Vec<String> = ["TMPDIR", "TEST_TMPDIR"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| v.len() >= 4 && (v.starts_with('/') || v.contains(":\\")))
        .collect();
    let userprofile_env = std::env::var("USERPROFILE")
        .ok()
        .filter(|h| h.len() >= 4 && h.contains(":\\"));
    for frag in fragments {
        let lower = frag.to_ascii_lowercase();
        if frag.contains("/Users/")
            || frag.contains("/home/")
            || frag.contains("/var/")
            || frag.contains("/tmp/")
            || frag.contains("/private/tmp/")
            || lower.contains("c:\\users\\")
            || frag.contains("$HOME")
        {
            return true;
        }
        if let Some(ref home) = home_env {
            if frag.contains(home.as_str()) {
                return true;
            }
        }
        for tmp in &tmp_envs {
            if frag.contains(tmp.as_str()) {
                return true;
            }
        }
        if let Some(ref up) = userprofile_env {
            if lower.contains(&up.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

fn has_embedded_hostname_or_user(fragments: &[String]) -> bool {
    let env_users: Vec<String> = ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| v.len() >= 3)
        .collect();
    let env_hosts: Vec<String> = ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| v.len() >= 3)
        .collect();

    for frag in fragments {
        let lower = frag.to_ascii_lowercase();
        if lower.contains("built-by")
            || lower.contains("build-host")
            || frag.contains("user.name")
            || lower.contains("hostname")
        {
            return true;
        }
        for u in &env_users {
            if contains_token_with_boundary(frag, u) {
                return true;
            }
        }
        for h in &env_hosts {
            if contains_token_with_boundary(frag, h) {
                return true;
            }
        }
    }
    false
}

/// JAR manifests (`*.MF`) wrap lines at 72 bytes with a `\r\n ` / `\n ` continuation; join them
/// so attribute values (e.g. absolute paths) are seen whole.
pub fn unwrap_manifest_text(text: &str) -> String {
    text.replace("\r\n ", "").replace("\n ", "").replace("\r ", "")
}

fn is_manifest_entry(name: &str) -> bool {
    name.to_ascii_uppercase().ends_with(".MF")
}

/// Text of an entry for line-level classification: UTF-8 only, manifests unwrapped.
fn entry_text(name: &str, bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    Some(if is_manifest_entry(name) {
        unwrap_manifest_text(text)
    } else {
        text.to_string()
    })
}

/// True when `line` holds an absolute path token: `/seg/seg...` starting at a token boundary, or a
/// Windows `X:\seg`.
fn has_absolute_path_token(line: &str) -> bool {
    let b = line.as_bytes();
    let seg = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'+' | b'@');
    for i in 0..b.len() {
        if b[i] == b'/' {
            let boundary = i == 0
                || matches!(b[i - 1], b' ' | b'\t' | b'=' | b':' | b'"' | b'\'' | b'(' | b',' | b';' | b'[');
            if !boundary {
                continue;
            }
            // Require `/seg/seg`.
            let mut j = i + 1;
            let start1 = j;
            while j < b.len() && seg(b[j]) {
                j += 1;
            }
            if j == start1 || j >= b.len() || b[j] != b'/' {
                continue;
            }
            let start2 = j + 1;
            let mut k = start2;
            while k < b.len() && seg(b[k]) {
                k += 1;
            }
            if k > start2 {
                return true;
            }
        } else if i + 3 < b.len()
            && b[i].is_ascii_alphabetic()
            && b[i + 1] == b':'
            && b[i + 2] == b'\\'
            && seg(b[i + 3])
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

fn is_timestamp_line(line: &str) -> bool {
    is_properties_date_comment(line)
        || is_timestamp_key_line(line)
        || normalize_iso_timestamps(line).1
}

fn category_severity(cat: DiffCategory) -> u8 {
    match cat {
        DiffCategory::EmbeddedAbsolutePath => 0,
        DiffCategory::EmbeddedHostnameOrUser => 1,
        DiffCategory::ContentDiff => 2,
        DiffCategory::LambdaNumbering => 3,
        DiffCategory::ReorderedLines => 4,
        DiffCategory::EntryOrder => 5,
        DiffCategory::Permissions => 6,
        DiffCategory::Timestamp => 7,
    }
}

/// Highest-severity category (embedded path > hostname/user > content > ... > timestamp).
fn primary_category(cats: &[DiffCategory]) -> DiffCategory {
    cats.iter()
        .copied()
        .min_by_key(|c| category_severity(*c))
        .unwrap_or(DiffCategory::ContentDiff)
}

/// Every category that explains a content difference between two versions of one entry, in
/// severity order. Text entries are compared line by line (manifests unwrapped first), so one
/// entry can be both `timestamp` and `embedded_absolute_path`.
fn classify_content_categories(entry_name: &str, bytes_a: &[u8], bytes_b: &[u8]) -> Vec<DiffCategory> {
    if normalize_lambda_bytes(bytes_a) == normalize_lambda_bytes(bytes_b)
        && (has_lambda_token(entry_name)
            || has_lambda_token(&String::from_utf8_lossy(bytes_a))
            || has_lambda_token(&String::from_utf8_lossy(bytes_b)))
    {
        return vec![DiffCategory::LambdaNumbering];
    }

    let mut cats = BTreeSet::new();
    if let (Some(ta), Some(tb)) = (entry_text(entry_name, bytes_a), entry_text(entry_name, bytes_b)) {
        if normalize_lambda_str(&ta) == normalize_lambda_str(&tb)
            && (has_lambda_token(&ta) || has_lambda_token(&tb))
        {
            return vec![DiffCategory::LambdaNumbering];
        }
        if lines_differ_only_in_timestamps(&ta, &tb) {
            return vec![DiffCategory::Timestamp];
        }
        if is_reordered_lines(&ta, &tb) {
            return vec![DiffCategory::ReorderedLines];
        }
        let lines = collect_differing_fragments(ta.as_bytes(), tb.as_bytes());
        let mut unexplained = false;
        for line in &lines {
            let one = std::slice::from_ref(line);
            let mut explained = false;
            if has_absolute_path_token(line) || has_embedded_absolute_path(one) {
                cats.insert(DiffCategory::EmbeddedAbsolutePath);
                explained = true;
            }
            if has_embedded_hostname_or_user(one) {
                cats.insert(DiffCategory::EmbeddedHostnameOrUser);
                explained = true;
            }
            if is_timestamp_line(line) {
                cats.insert(DiffCategory::Timestamp);
                explained = true;
            }
            unexplained |= !explained;
        }
        if unexplained || cats.is_empty() {
            cats.insert(DiffCategory::ContentDiff);
        }
    } else {
        let frags = collect_differing_fragments(bytes_a, bytes_b);
        if has_embedded_absolute_path(&frags) {
            cats.insert(DiffCategory::EmbeddedAbsolutePath);
        }
        if has_embedded_hostname_or_user(&frags) {
            cats.insert(DiffCategory::EmbeddedHostnameOrUser);
        }
        if cats.is_empty() {
            cats.insert(DiffCategory::ContentDiff);
        }
    }
    let mut out: Vec<DiffCategory> = cats.into_iter().collect();
    out.sort_by_key(|c| category_severity(*c));
    out
}

fn classify_single_entry_categories(
    entry_name: &str,
    data: &[u8],
    is_lambda_pair: bool,
) -> Vec<DiffCategory> {
    if is_lambda_pair {
        return vec![DiffCategory::LambdaNumbering];
    }
    let mut cats = BTreeSet::new();
    if let Some(text) = entry_text(entry_name, data) {
        for line in text.lines() {
            let owned = line.to_string();
            let one = std::slice::from_ref(&owned);
            if has_absolute_path_token(line) || has_embedded_absolute_path(one) {
                cats.insert(DiffCategory::EmbeddedAbsolutePath);
            }
            if has_embedded_hostname_or_user(one) {
                cats.insert(DiffCategory::EmbeddedHostnameOrUser);
            }
        }
    } else {
        let frags = collect_differing_fragments(data, &[]);
        if has_embedded_absolute_path(&frags) {
            cats.insert(DiffCategory::EmbeddedAbsolutePath);
        }
        if has_embedded_hostname_or_user(&frags) {
            cats.insert(DiffCategory::EmbeddedHostnameOrUser);
        }
    }
    if cats.is_empty() {
        cats.insert(DiffCategory::ContentDiff);
    }
    let mut out: Vec<DiffCategory> = cats.into_iter().collect();
    out.sort_by_key(|c| category_severity(*c));
    out
}

const SMALL_TEXT_DIFF_MAX_BYTES: usize = 64 * 1024;
const MAX_TEXT_DIFF_ITEMS: usize = 8;
const MAX_TEXT_DIFF_LINE_CHARS: usize = 200;

fn has_binary_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".class", ".jar", ".zip", ".war", ".ear", ".aar", ".jmod", ".gz", ".tgz", ".xz", ".zst",
        ".bz2", ".tar", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".bmp", ".pdf",
        ".wasm", ".so", ".dylib", ".dll", ".exe", ".o", ".a",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn has_binary_control_chars(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

fn is_small_text_entry(name: &str, bytes_a: &[u8], bytes_b: &[u8]) -> bool {
    if has_binary_extension(name)
        || bytes_a.len() > SMALL_TEXT_DIFF_MAX_BYTES
        || bytes_b.len() > SMALL_TEXT_DIFF_MAX_BYTES
        || bytes_a.contains(&0u8)
        || bytes_b.contains(&0u8)
    {
        return false;
    }
    let (Ok(ta), Ok(tb)) = (std::str::from_utf8(bytes_a), std::str::from_utf8(bytes_b)) else {
        return false;
    };
    !has_binary_control_chars(ta) && !has_binary_control_chars(tb)
}

fn is_kv_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
}

fn parse_kv_line(line: &str, is_manifest: bool) -> Option<(&str, char, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
        return None;
    }
    let sep_idx = if is_manifest {
        trimmed.find(':')?
    } else {
        match (trimmed.find('='), trimmed.find(':')) {
            (Some(e), Some(c)) => e.min(c),
            (Some(e), None) => e,
            (None, Some(c)) => c,
            (None, None) => return None,
        }
    };
    let sep = trimmed.as_bytes()[sep_idx] as char;
    let key = trimmed[..sep_idx].trim_end();
    if key.is_empty() || !key.chars().all(is_kv_key_char) {
        return None;
    }
    let rest = &trimmed[sep_idx + 1..];
    if sep == ':' && rest.starts_with("//") {
        return None;
    }
    Some((key, sep, rest.trim_start()))
}

fn targeted_remediation_for_key(key: &str) -> Option<&'static str> {
    match key.to_ascii_lowercase().as_str() {
        "bnd-lastmodified" => Some(
            "Bnd-LastModified: configure bnd with '-noextraheaders: true' or '-reproducible: true' to suppress build timestamp headers.",
        ),
        "build-time"
        | "built-time"
        | "build-date"
        | "built-date"
        | "build-timestamp"
        | "built-timestamp"
        | "build-date-utc"
        | "created-time"
        | "implementation-timestamp" => Some(
            "Manifest timestamp attributes (e.g. Build-Time/Built-Date): remove them or pin to a fixed value / SOURCE_DATE_EPOCH.",
        ),
        "built-by" | "build-jdk" | "build-jdk-spec" | "build-host" | "created-by" => Some(
            "Host/JDK manifest attributes (e.g. Built-By/Build-Jdk): remove or pin them for reproducible archives.",
        ),
        "build-dir" | "build-path" | "project-dir" | "workspace" => Some(
            "Manifest/config path attribute: remove absolute workspace paths or write relative paths instead.",
        ),
        _ => None,
    }
}

const PATH_ATTRIBUTE_REMEDIATION: &str =
    "Manifest/config path attribute: remove absolute workspace paths or write relative paths instead.";

fn push_unique_remediation(out: &mut Vec<String>, msg: &str) {
    if !out.iter().any(|existing| existing == msg) {
        out.push(msg.to_string());
    }
}

fn truncate_diff_line(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let prefix: String = taken.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{prefix}...")
    } else {
        taken
    }
}

fn collect_kv_and_plain_lines<'a>(
    text: &'a str,
    is_manifest: bool,
) -> (
    BTreeMap<(String, usize), (char, String, String)>,
    Vec<&'a str>,
) {
    let mut kv = BTreeMap::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut plain = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((key, sep, val)) = parse_kv_line(trimmed, is_manifest) {
            let idx = counts.entry(key.to_string()).or_insert(0);
            kv.insert(
                (key.to_string(), *idx),
                (sep, val.to_string(), trimmed.to_string()),
            );
            *idx += 1;
        } else {
            plain.push(trimmed);
        }
    }
    (kv, plain)
}

fn compute_text_diff_and_remediation(
    entry_name: &str,
    bytes_a: &[u8],
    bytes_b: &[u8],
) -> (Vec<String>, Option<String>) {
    if !is_small_text_entry(entry_name, bytes_a, bytes_b) {
        return (Vec::new(), None);
    }
    let (Some(ta), Some(tb)) = (entry_text(entry_name, bytes_a), entry_text(entry_name, bytes_b))
    else {
        return (Vec::new(), None);
    };

    let is_manifest = is_manifest_entry(entry_name);
    let (kv_a, plain_a) = collect_kv_and_plain_lines(&ta, is_manifest);
    let (kv_b, plain_b) = collect_kv_and_plain_lines(&tb, is_manifest);

    let all_kv_keys: BTreeSet<(String, usize)> =
        kv_a.keys().chain(kv_b.keys()).cloned().collect();
    let mut diffs = Vec::new();
    let mut targeted = Vec::new();

    for k in all_kv_keys {
        let key = &k.0;
        match (kv_a.get(&k), kv_b.get(&k)) {
            (Some((sep, va, raw_a)), Some((_, vb, raw_b))) => {
                if va != vb {
                    let formatted = if *sep == ':' {
                        format!("{key}: {va} -> {vb}")
                    } else {
                        format!("{key}={va} -> {vb}")
                    };
                    diffs.push(truncate_diff_line(&formatted, MAX_TEXT_DIFF_LINE_CHARS));
                    if let Some(rem) = targeted_remediation_for_key(key) {
                        push_unique_remediation(&mut targeted, rem);
                    }
                    if has_absolute_path_token(raw_a) || has_absolute_path_token(raw_b) {
                        push_unique_remediation(&mut targeted, PATH_ATTRIBUTE_REMEDIATION);
                    }
                }
            }
            (Some((_, _, raw_a)), None) => {
                diffs.push(truncate_diff_line(
                    &format!("- {raw_a}"),
                    MAX_TEXT_DIFF_LINE_CHARS,
                ));
                if let Some(rem) = targeted_remediation_for_key(key) {
                    push_unique_remediation(&mut targeted, rem);
                }
                if has_absolute_path_token(raw_a) {
                    push_unique_remediation(&mut targeted, PATH_ATTRIBUTE_REMEDIATION);
                }
            }
            (None, Some((_, _, raw_b))) => {
                diffs.push(truncate_diff_line(
                    &format!("+ {raw_b}"),
                    MAX_TEXT_DIFF_LINE_CHARS,
                ));
                if let Some(rem) = targeted_remediation_for_key(key) {
                    push_unique_remediation(&mut targeted, rem);
                }
                if has_absolute_path_token(raw_b) {
                    push_unique_remediation(&mut targeted, PATH_ATTRIBUTE_REMEDIATION);
                }
            }
            (None, None) => unreachable!(),
        }
    }

    let plain_len = plain_a.len().max(plain_b.len());
    for i in 0..plain_len {
        match (plain_a.get(i), plain_b.get(i)) {
            (Some(&la), Some(&lb)) => {
                if la != lb {
                    diffs.push(truncate_diff_line(
                        &format!("{la} -> {lb}"),
                        MAX_TEXT_DIFF_LINE_CHARS,
                    ));
                    if has_absolute_path_token(la) || has_absolute_path_token(lb) {
                        push_unique_remediation(&mut targeted, PATH_ATTRIBUTE_REMEDIATION);
                    }
                }
            }
            (Some(&la), None) => {
                diffs.push(truncate_diff_line(
                    &format!("- {la}"),
                    MAX_TEXT_DIFF_LINE_CHARS,
                ));
                if has_absolute_path_token(la) {
                    push_unique_remediation(&mut targeted, PATH_ATTRIBUTE_REMEDIATION);
                }
            }
            (None, Some(&lb)) => {
                diffs.push(truncate_diff_line(
                    &format!("+ {lb}"),
                    MAX_TEXT_DIFF_LINE_CHARS,
                ));
                if has_absolute_path_token(lb) {
                    push_unique_remediation(&mut targeted, PATH_ATTRIBUTE_REMEDIATION);
                }
            }
            (None, None) => unreachable!(),
        }
    }

    if diffs.is_empty() {
        let lines_a: Vec<&str> = ta.lines().collect();
        let lines_b: Vec<&str> = tb.lines().collect();
        let max_lines = lines_a.len().max(lines_b.len());
        for i in 0..max_lines {
            match (lines_a.get(i), lines_b.get(i)) {
                (Some(&la), Some(&lb)) if la != lb => {
                    diffs.push(truncate_diff_line(
                        &format!("{la} -> {lb}"),
                        MAX_TEXT_DIFF_LINE_CHARS,
                    ));
                }
                (Some(&la), None) => {
                    diffs.push(truncate_diff_line(
                        &format!("- {la}"),
                        MAX_TEXT_DIFF_LINE_CHARS,
                    ));
                }
                (None, Some(&lb)) => {
                    diffs.push(truncate_diff_line(
                        &format!("+ {lb}"),
                        MAX_TEXT_DIFF_LINE_CHARS,
                    ));
                }
                _ => {}
            }
        }
    }

    if diffs.len() > MAX_TEXT_DIFF_ITEMS {
        let extra = diffs.len() - MAX_TEXT_DIFF_ITEMS;
        diffs.truncate(MAX_TEXT_DIFF_ITEMS);
        diffs.push(format!("... (+{extra} more differing line(s))"));
    }

    let remediation = if targeted.is_empty() {
        None
    } else {
        Some(targeted.join(" "))
    };
    (diffs, remediation)
}

fn build_content_changed_detail_and_remediation(
    entry_name: &str,
    bytes_a: &[u8],
    bytes_b: &[u8],
    base_detail: String,
    primary_cat: DiffCategory,
) -> (String, Vec<String>, String) {
    let (text_diffs, targeted_remediation) =
        compute_text_diff_and_remediation(entry_name, bytes_a, bytes_b);
    let detail = if text_diffs.is_empty() {
        base_detail
    } else {
        let preview = text_diffs
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        format!("{base_detail}; {preview}")
    };
    let remediation = targeted_remediation
        .unwrap_or_else(|| remediation_for_category(primary_cat).to_string());
    (detail, text_diffs, remediation)
}

/// One place where a root directory string occurs inside an artifact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootOccurrence {
    /// Archive entry name (or relative file path inside a directory, or the file name).
    pub entry: String,
    /// The (manifest-unwrapped) line or printable string containing the root, truncated to 240 chars.
    pub line: String,
}

const MAX_ROOT_OCCURRENCES: usize = 50;

fn push_root_occurrences(entry: &str, bytes: &[u8], root: &str, out: &mut Vec<RootOccurrence>) {
    let candidates: Vec<String> = match entry_text(entry, bytes) {
        Some(text) => text.lines().map(str::to_string).collect(),
        None => extract_printable_strings(bytes),
    };
    for line in candidates {
        if out.len() >= MAX_ROOT_OCCURRENCES {
            return;
        }
        if line.contains(root) {
            out.push(RootOccurrence {
                entry: entry.to_string(),
                line: line.chars().take(240).collect(),
            });
        }
    }
}

/// Finds where `root` (e.g. an absolute workspace directory) occurs in an artifact: every archive
/// entry after decompression, manifests with continuation lines unwrapped, regular files, or every
/// file under a directory (nested archives included). Returns at most 50 occurrences.
pub fn find_root_occurrences(path: &Path, root: &str) -> Result<Vec<RootOccurrence>> {
    let root = root.trim_end_matches(['/', '\\']);
    let mut out = Vec::new();
    if root.len() < 2 {
        return Ok(out);
    }
    if path.is_dir() {
        let (entries, _) = collect_directory_entries(path)?;
        for (segments, item) in entries {
            let rel = format_rel_segments(&segments);
            match item {
                DirEntryValue::File { path: full, .. } => {
                    let bytes = fs::read(&full)
                        .with_context(|| format!("failed to read '{}'", full.display()))?;
                    if is_archive_bytes_or_ext(&full, &bytes) {
                        if let Ok(zip_entries) = read_zip_entries_with_data(&bytes) {
                            for (info, data) in &zip_entries {
                                push_root_occurrences(
                                    &format!("{rel}!/{}", info.name),
                                    data,
                                    root,
                                    &mut out,
                                );
                            }
                            continue;
                        }
                    }
                    push_root_occurrences(&rel, &bytes, root, &mut out);
                }
                DirEntryValue::Symlink { target, .. } => {
                    if target.contains(root) {
                        out.push(RootOccurrence {
                            entry: rel,
                            line: format!("symlink -> {}", target.chars().take(220).collect::<String>()),
                        });
                    }
                }
                DirEntryValue::Special { .. } => {}
            }
            if out.len() >= MAX_ROOT_OCCURRENCES {
                break;
            }
        }
    } else {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bytes = fs::read(path).with_context(|| format!("failed to read '{}'", path.display()))?;
        if is_archive_bytes_or_ext(path, &bytes) {
            if let Ok(entries) = read_zip_entries_with_data(&bytes) {
                for (info, data) in &entries {
                    push_root_occurrences(&format!("{name}!/{}", info.name), data, root, &mut out);
                }
                return Ok(out);
            }
        }
        push_root_occurrences(&name, &bytes, root, &mut out);
    }
    Ok(out)
}

fn normalize_manifest_path(raw: &str) -> String {
    let s = raw.trim().replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_string()
}

/// Load a Gradle/build artifact writers manifest mapping output paths to producer task paths.
///
/// Supports both `{"artifactWriters": {"path": ":task"}}` and
/// `{"tasks": [{"taskPath": ":task", "outputs": ["path"]}]}` shapes.
pub fn load_artifact_writers_manifest(path: &Path) -> Result<BTreeMap<String, String>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read artifact writers manifest '{}'", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse artifact writers manifest '{}'", path.display()))?;

    let mut writers = BTreeMap::new();
    if let Some(map) = val.get("artifactWriters").and_then(|v| v.as_object()) {
        for (out_path, task_val) in map {
            if let Some(task) = task_val.as_str() {
                writers.insert(normalize_manifest_path(out_path), task.to_string());
            }
        }
    }
    if let Some(tasks) = val.get("tasks").and_then(|v| v.as_array()) {
        for task_obj in tasks {
            let Some(task_path) = task_obj.get("taskPath").and_then(|v| v.as_str()) else {
                continue;
            };
            if let Some(outputs) = task_obj.get("outputs").and_then(|v| v.as_array()) {
                for out in outputs {
                    if let Some(out_str) = out.as_str() {
                        writers.insert(normalize_manifest_path(out_str), task_path.to_string());
                    }
                }
            }
        }
    }
    Ok(writers)
}

fn resolve_writer_for_path(
    entry_path: &str,
    artifact_paths: (&str, &str),
    writers: Option<&BTreeMap<String, String>>,
) -> Option<String> {
    let writers = writers?;
    if writers.is_empty() {
        return None;
    }

    let mut candidates = Vec::new();
    let norm_entry = normalize_manifest_path(entry_path);
    candidates.push(norm_entry.clone());
    if let Some((outer, inner)) = norm_entry.split_once("!/") {
        candidates.push(inner.to_string());
        candidates.push(outer.to_string());
    }
    for raw_art in [artifact_paths.0, artifact_paths.1] {
        let norm_art = normalize_manifest_path(raw_art);
        if !norm_art.is_empty() {
            candidates.push(norm_art);
        }
    }

    for cand in &candidates {
        if let Some(task) = writers.get(cand) {
            return Some(task.clone());
        }
    }

    // Fallback to longest path-boundary suffix match for deterministic attribution.
    let mut best: Option<(usize, &str, &str)> = None;
    for cand in &candidates {
        let suffix = format!("/{cand}");
        for (manifest_path, task) in writers {
            if manifest_path.ends_with(&suffix) {
                let score = cand.len();
                let replace = best
                    .map(|(best_score, best_key, _)| {
                        score > best_score || (score == best_score && manifest_path.as_str() < best_key)
                    })
                    .unwrap_or(true);
                if replace {
                    best = Some((score, manifest_path.as_str(), task.as_str()));
                }
            }
        }
    }
    best.map(|(_, _, task)| task.to_string())
}

fn finalize_diff_metadata(
    diffs: &mut Vec<ArtifactEntryDiff>,
    artifact_paths: (&str, &str),
    writers: Option<&BTreeMap<String, String>>,
    max_entries: usize,
) -> (Vec<DiffCategory>, Vec<String>, BTreeMap<String, String>, usize, bool) {
    let mut category_set = BTreeSet::new();
    let mut writer_attribution = BTreeMap::new();
    let mut targeted_remediations: Vec<String> = Vec::new();

    for diff in diffs.iter_mut() {
        category_set.extend(diff.categories.iter().copied());
        if let Some(cat) = diff.category {
            category_set.insert(cat);
            if diff.remediation.is_none() {
                diff.remediation = Some(remediation_for_category(cat).to_string());
            }
        }
        if let Some(ref rem) = diff.remediation {
            let is_category_default = diff
                .category
                .is_some_and(|c| remediation_for_category(c) == rem.as_str())
                || diff
                    .categories
                    .iter()
                    .any(|&c| remediation_for_category(c) == rem.as_str());
            if !is_category_default && !targeted_remediations.contains(rem) {
                targeted_remediations.push(rem.clone());
            }
        }
        if diff.writer_task.is_none() {
            diff.writer_task = resolve_writer_for_path(&diff.path, artifact_paths, writers);
        }
        if let Some(ref task) = diff.writer_task {
            writer_attribution.insert(diff.path.clone(), task.clone());
        }
    }

    let categories: Vec<DiffCategory> = category_set.into_iter().collect();
    let mut remediations = targeted_remediations;
    for &c in &categories {
        let rem = remediation_for_category(c).to_string();
        if !remediations.contains(&rem) {
            remediations.push(rem);
        }
    }
    let total_diffs = diffs.len();
    let truncated = total_diffs > max_entries;
    if truncated {
        diffs.truncate(max_entries);
    }

    (categories, remediations, writer_attribution, total_diffs, truncated)
}

fn key_zip_entries_with_data<'a>(
    entries: &'a [(ZipEntryInfo, Vec<u8>)],
) -> BTreeMap<(String, usize), (&'a ZipEntryInfo, &'a [u8])> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut keyed = BTreeMap::new();
    for (entry, data) in entries {
        let count = seen.entry(entry.name.clone()).or_insert(0);
        keyed.insert((entry.name.clone(), *count), (entry, data.as_slice()));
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

/// Raw per-entry container fields that the entry-level comparison does not look at.
#[derive(PartialEq)]
struct RawZipEntryLayout {
    cd_version_made_by: u16,
    cd_version_needed: u16,
    cd_flags: u16,
    internal_attr: u16,
    cd_extra: Vec<u8>,
    entry_comment: Vec<u8>,
    local_version_needed: u16,
    local_flags: u16,
    local_extra: Vec<u8>,
    local_header_offset: usize,
    local_header_order: usize,
}

struct RawZipLayout {
    comment: Vec<u8>,
    prefix: Vec<u8>,
    padding: Vec<(u8, Vec<u8>)>,
    entries: Vec<((String, usize), RawZipEntryLayout)>,
}

fn data_descriptor_len(
    data: &[u8],
    payload_end: usize,
    expected_crc: u32,
    is_zip64: bool,
) -> usize {
    const DD_SIG: u32 = 0x0807_4b50;
    let sizes_len = if is_zip64 { 16 } else { 8 };
    if read_u32_le(data, payload_end).ok() == Some(DD_SIG) {
        let with_sig = 4 + 4 + sizes_len;
        if payload_end + with_sig <= data.len()
            && read_u32_le(data, payload_end + 4).ok() == Some(expected_crc)
        {
            return with_sig;
        }
    }
    let without_sig = 4 + sizes_len;
    if payload_end + without_sig <= data.len()
        && read_u32_le(data, payload_end).ok() == Some(expected_crc)
    {
        return without_sig;
    }
    0
}

/// Archive comment, bytes before the first entry, unreferenced gap/padding slices, and per-entry
/// raw header fields, in central-directory order.
fn raw_zip_layout(data: &[u8]) -> Option<RawZipLayout> {
    let eocd = find_eocd_offset(data).ok()?;
    let comment = data.get(eocd + 22..)?.to_vec();
    let mut cd_size = u64::from(read_u32_le(data, eocd + 12).ok()?);
    let mut cd_offset = u64::from(read_u32_le(data, eocd + 16).ok()?);
    let mut extra_container_spans: Vec<(usize, usize)> = Vec::new();

    if eocd >= 20 && read_u32_le(data, eocd - 20).ok()? == ZIP64_EOCD_LOCATOR_SIG {
        let z64_off = usize::try_from(read_u64_le(data, eocd - 12).ok()?).ok()?;
        if z64_off.checked_add(56).is_some_and(|end| end <= data.len())
            && read_u32_le(data, z64_off).ok()? == ZIP64_EOCD_SIG
        {
            let record_body_len = usize::try_from(read_u64_le(data, z64_off + 4).ok()?).ok()?;
            let z64_end = z64_off.checked_add(12)?.checked_add(record_body_len)?.min(eocd);
            if cd_size == u64::from(u32::MAX) {
                cd_size = read_u64_le(data, z64_off + 40).ok()?;
            }
            if cd_offset == u64::from(u32::MAX) {
                cd_offset = read_u64_le(data, z64_off + 48).ok()?;
            }
            extra_container_spans.push((z64_off, z64_end));
            extra_container_spans.push((eocd - 20, eocd));
        }
    }

    let cd_start = usize::try_from(cd_offset).ok()?;
    let cd_len = usize::try_from(cd_size).ok()?;
    let cd_end = cd_start.checked_add(cd_len)?.min(data.len());
    let mut entries = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut entry_spans: Vec<(usize, usize)> = Vec::new();
    let mut pos = cd_start;
    while pos + 46 <= cd_end && read_u32_le(data, pos).ok()? == CD_SIG {
        let cd_flags = read_u16_le(data, pos + 8).ok()?;
        let crc32 = read_u32_le(data, pos + 16).ok()?;
        let mut compressed_size = u64::from(read_u32_le(data, pos + 20).ok()?);
        let mut uncompressed_size = u64::from(read_u32_le(data, pos + 24).ok()?);
        let name_len = read_u16_le(data, pos + 28).ok()? as usize;
        let extra_len = read_u16_le(data, pos + 30).ok()? as usize;
        let comment_len = read_u16_le(data, pos + 32).ok()? as usize;
        let mut local_header_offset = u64::from(read_u32_le(data, pos + 42).ok()?);
        let name_start = pos + 46;
        let extra_start = name_start.checked_add(name_len)?;
        let comment_start = extra_start.checked_add(extra_len)?;
        let next = comment_start.checked_add(comment_len)?;
        if next > cd_end {
            return None;
        }
        let name = String::from_utf8_lossy(data.get(name_start..extra_start)?).into_owned();
        let cd_extra = data.get(extra_start..comment_start)?.to_vec();
        let raw_comp_is_max = compressed_size == u64::from(u32::MAX);
        let raw_uncomp_is_max = uncompressed_size == u64::from(u32::MAX);
        apply_zip64_extra(
            &cd_extra,
            &mut uncompressed_size,
            &mut compressed_size,
            &mut local_header_offset,
        );
        let lfh = usize::try_from(local_header_offset).ok()?;
        let lfh_name_len = read_u16_le(data, lfh.checked_add(26)?).ok()? as usize;
        let lfh_extra_len = read_u16_le(data, lfh.checked_add(28)?).ok()? as usize;
        let lfh_extra_start = lfh.checked_add(30)?.checked_add(lfh_name_len)?;
        let lfh_extra_end = lfh_extra_start.checked_add(lfh_extra_len)?;
        let local_flags = read_u16_le(data, lfh.checked_add(6)?).ok()?;
        let comp_len_usize = usize::try_from(compressed_size).ok()?;
        let payload_end = lfh_extra_end.checked_add(comp_len_usize)?;
        let dd_len = if ((cd_flags | local_flags) & 0x0008) != 0 {
            data_descriptor_len(
                data,
                payload_end,
                crc32,
                raw_comp_is_max || raw_uncomp_is_max,
            )
        } else {
            0
        };
        let entry_end = payload_end.checked_add(dd_len)?.min(eocd);
        entry_spans.push((lfh, entry_end));

        let occ = seen.entry(name.clone()).or_insert(0);
        let key = (name, *occ);
        *occ += 1;

        entries.push((
            key,
            RawZipEntryLayout {
                cd_version_made_by: read_u16_le(data, pos + 4).ok()?,
                cd_version_needed: read_u16_le(data, pos + 6).ok()?,
                cd_flags,
                internal_attr: read_u16_le(data, pos + 36).ok()?,
                cd_extra,
                entry_comment: data.get(comment_start..next)?.to_vec(),
                local_version_needed: read_u16_le(data, lfh + 4).ok()?,
                local_flags,
                local_extra: data.get(lfh_extra_start..lfh_extra_end)?.to_vec(),
                local_header_offset: lfh,
                local_header_order: 0,
            },
        ));
        pos = next;
    }

    let mut phys_indices: Vec<usize> = (0..entries.len()).collect();
    phys_indices.sort_by_key(|&i| (entries[i].1.local_header_offset, i));
    for (phys_rank, orig_idx) in phys_indices.into_iter().enumerate() {
        entries[orig_idx].1.local_header_order = phys_rank;
    }

    let first_entry = entry_spans
        .iter()
        .map(|&(s, _)| s)
        .min()
        .unwrap_or(cd_start)
        .min(cd_start);
    let prefix = data.get(..first_entry)?.to_vec();

    let mut covered = entry_spans;
    covered.push((cd_start.min(eocd), cd_end.min(eocd)));
    covered.extend(extra_container_spans);
    covered.sort_unstable();

    let mut padding = Vec::new();
    let mut cursor = first_entry;
    for (start, end) in covered {
        let s = start.max(first_entry).min(eocd);
        let e = end.max(s).min(eocd);
        if s > cursor {
            let region_tag = if cursor < cd_start { 0 } else { 1 };
            padding.push((region_tag, data.get(cursor..s)?.to_vec()));
        }
        cursor = cursor.max(e);
    }
    if cursor < eocd {
        let region_tag = if cursor < cd_start { 0 } else { 1 };
        padding.push((region_tag, data.get(cursor..eocd)?.to_vec()));
    }

    Some(RawZipLayout {
        comment,
        prefix,
        padding,
        entries,
    })
}

fn push_matched_raw_entry_diff(
    out: &mut Vec<(String, String, ContainerCause)>,
    name: &str,
    ra: &RawZipEntryLayout,
    rb: &RawZipEntryLayout,
    strip_local_extra_timestamps: bool,
) {
    let mut reasons = Vec::new();
    if ra.cd_version_made_by != rb.cd_version_made_by {
        reasons.push(format!(
            "version_made_by={:#06x}->{:#06x}",
            ra.cd_version_made_by, rb.cd_version_made_by
        ));
    }
    if ra.cd_version_needed != rb.cd_version_needed
        || ra.local_version_needed != rb.local_version_needed
    {
        reasons.push("version_needed differs".to_string());
    }
    if ra.cd_flags != rb.cd_flags || ra.local_flags != rb.local_flags {
        let dd = |f: u16| f & 0x0008 != 0;
        reasons.push(format!(
            "general-purpose flags {:#06x}->{:#06x} (data descriptor {}->{})",
            ra.local_flags,
            rb.local_flags,
            dd(ra.local_flags),
            dd(rb.local_flags)
        ));
    }
    if ra.internal_attr != rb.internal_attr {
        reasons.push("internal_attr differs".to_string());
    }
    if ra.entry_comment != rb.entry_comment {
        reasons.push("entry comment differs".to_string());
    }
    let local_extra_differs = if strip_local_extra_timestamps {
        strip_timestamp_extra_fields(&ra.local_extra) != strip_timestamp_extra_fields(&rb.local_extra)
    } else {
        ra.local_extra != rb.local_extra
    };
    if local_extra_differs {
        reasons.push(format!(
            "local-header extra field {}B->{}B",
            ra.local_extra.len(),
            rb.local_extra.len()
        ));
    }
    if !reasons.is_empty() {
        out.push((name.to_string(), reasons.join(", "), ContainerCause::Container));
    }
}

fn total_padding_bytes(padding: &[(u8, Vec<u8>)]) -> usize {
    padding.iter().map(|(_, bytes)| bytes.len()).sum()
}

/// Explains why two archives whose entries all match (same names, order, content, timestamps and
/// metadata) still differ byte-wise. Each item is `(path, detail, cause)`. Never empty: when no
/// cause is identified it returns one `Unexplained` item, so byte-different archives
/// are never reported as identical.
fn archive_container_differences(
    bytes_a: &[u8],
    bytes_b: &[u8],
    entries_a: &[(ZipEntryInfo, Vec<u8>)],
    entries_b: &[(ZipEntryInfo, Vec<u8>)],
) -> Vec<(String, String, ContainerCause)> {
    const ARCHIVE: &str = "(archive)";
    let mut out = Vec::new();
    if entries_a.len() != entries_b.len() {
        out.push((
            ARCHIVE.to_string(),
            format!("entry count {} -> {}", entries_a.len(), entries_b.len()),
            ContainerCause::Container,
        ));
    }
    for ((ea, _), (eb, _)) in entries_a.iter().zip(entries_b.iter()) {
        if ea.compressed_sha256 != eb.compressed_sha256 {
            out.push((
                ea.name.clone(),
                format!(
                    "compressed stream differs with identical content (method {}, {} vs {} compressed bytes): different compression level or deflater",
                    ea.compression_method, ea.compressed_size, eb.compressed_size
                ),
                ContainerCause::Container,
            ));
        }
        if ea.extra_field != eb.extra_field {
            out.push((
                ea.name.clone(),
                "central-directory extended-timestamp/NTFS extra field differs".to_string(),
                ContainerCause::Timestamp,
            ));
        }
    }
    if let (Some(layout_a), Some(layout_b)) = (raw_zip_layout(bytes_a), raw_zip_layout(bytes_b)) {
        if layout_a.comment != layout_b.comment {
            out.push((
                ARCHIVE.to_string(),
                format!(
                    "archive comment differs ({} vs {} bytes)",
                    layout_a.comment.len(),
                    layout_b.comment.len()
                ),
                ContainerCause::Container,
            ));
        }
        if layout_a.prefix != layout_b.prefix {
            out.push((
                ARCHIVE.to_string(),
                format!(
                    "bytes before the first entry differ ({} vs {} bytes, e.g. a launcher stub)",
                    layout_a.prefix.len(),
                    layout_b.prefix.len()
                ),
                ContainerCause::Container,
            ));
        }
        if layout_a.padding != layout_b.padding {
            out.push((
                ARCHIVE.to_string(),
                format!(
                    "unreferenced container padding bytes differ ({} vs {} bytes)",
                    total_padding_bytes(&layout_a.padding),
                    total_padding_bytes(&layout_b.padding)
                ),
                ContainerCause::Container,
            ));
        }
        for (i, ((_, ra), (_, rb))) in layout_a
            .entries
            .iter()
            .zip(layout_b.entries.iter())
            .enumerate()
        {
            if ra == rb {
                continue;
            }
            let name = entries_a
                .get(i)
                .map(|(e, _)| e.name.clone())
                .unwrap_or_else(|| format!("entry #{i}"));
            push_matched_raw_entry_diff(&mut out, &name, ra, rb, false);
        }
    }
    if out.is_empty() {
        out.push((
            ARCHIVE.to_string(),
            "archives contain identical entries but their bytes differ for an unidentified container-level reason".to_string(),
            ContainerCause::Unexplained,
        ));
    }
    out
}

fn push_container_cause_diff(
    diffs: &mut Vec<ArtifactEntryDiff>,
    container_remediations: &mut Vec<String>,
    timestamp_changed: &mut usize,
    metadata_changed: &mut usize,
    path: String,
    detail: String,
    cause: ContainerCause,
) {
    let kind = if cause == ContainerCause::Timestamp {
        *timestamp_changed += 1;
        EntryDiffKind::TimestampChanged
    } else {
        *metadata_changed += 1;
        EntryDiffKind::MetadataChanged
    };
    let remediation = cause.remediation().to_string();
    if !container_remediations.contains(&remediation) {
        container_remediations.push(remediation.clone());
    }
    diffs.push(ArtifactEntryDiff {
        path,
        kind,
        detail: format!("{}: {detail}", cause.label()),
        sha256_a: None,
        sha256_b: None,
        timestamp_a: None,
        timestamp_b: None,
        index_a: None,
        index_b: None,
        category: Some(cause.category()),
        categories: Vec::new(),
        text_diffs: Vec::new(),
        remediation: Some(remediation),
        writer_task: None,
    });
}

fn push_exec_mode_diff(
    diffs: &mut Vec<ArtifactEntryDiff>,
    rel: String,
    sha256_a: &str,
    sha256_b: &str,
    exec_a: Option<u32>,
    exec_b: Option<u32>,
) {
    diffs.push(ArtifactEntryDiff {
        path: rel,
        kind: EntryDiffKind::MetadataChanged,
        detail: format!(
            "executable permissions differ ({:#05o} vs {:#05o})",
            exec_a.unwrap_or(0),
            exec_b.unwrap_or(0)
        ),
        sha256_a: Some(sha256_a.to_string()),
        sha256_b: Some(sha256_b.to_string()),
        timestamp_a: None,
        timestamp_b: None,
        index_a: None,
        index_b: None,
        category: Some(DiffCategory::Permissions),
        categories: vec![DiffCategory::Permissions],
        text_diffs: Vec::new(),
        remediation: Some(remediation_for_category(DiffCategory::Permissions).to_string()),
        writer_task: None,
    });
}

fn diff_archive_bytes(
    path_a: &str,
    bytes_a: &[u8],
    path_b: &str,
    bytes_b: &[u8],
    max_entries: usize,
    writers: Option<&BTreeMap<String, String>>,
    exec_modes: Option<(Option<u32>, Option<u32>)>,
) -> Result<ArtifactDiffReport> {
    let sha256_a = sha256_prefixed(bytes_a);
    let sha256_b = sha256_prefixed(bytes_b);
    let exec_differs = matches!(exec_modes, Some((Some(a), Some(b))) if a != b);
    let content_bytes_identical = bytes_a == bytes_b;
    let bytes_identical = content_bytes_identical && !exec_differs;

    let entries_a = read_zip_entries_with_data(bytes_a)
        .with_context(|| format!("failed to parse ZIP/JAR archive '{path_a}'"))?;
    let entries_b = read_zip_entries_with_data(bytes_b)
        .with_context(|| format!("failed to parse ZIP/JAR archive '{path_b}'"))?;

    let map_a = key_zip_entries_with_data(&entries_a);
    let map_b = key_zip_entries_with_data(&entries_b);
    let all_keys: BTreeSet<(String, usize)> =
        map_a.keys().chain(map_b.keys()).cloned().collect();

    let mut only_a_lambda_norm = BTreeSet::new();
    let mut only_b_lambda_norm = BTreeSet::new();
    for key in &all_keys {
        match (map_a.get(key), map_b.get(key)) {
            (Some((ea, _)), None) if has_lambda_token(&ea.name) => {
                only_a_lambda_norm.insert(normalize_lambda_str(&ea.name));
            }
            (None, Some((eb, _))) if has_lambda_token(&eb.name) => {
                only_b_lambda_norm.insert(normalize_lambda_str(&eb.name));
            }
            _ => {}
        }
    }

    let mut diffs = Vec::new();
    let mut only_in_a = 0usize;
    let mut only_in_b = 0usize;
    let mut content_changed = 0usize;
    let mut timestamp_changed = 0usize;
    let mut order_changed = 0usize;
    let mut metadata_changed = 0usize;
    let mut matched_same_content_keys: Vec<(String, usize)> = Vec::new();
    let layouts = if !content_bytes_identical {
        (raw_zip_layout(bytes_a), raw_zip_layout(bytes_b))
    } else {
        (None, None)
    };
    let raw_map_a: BTreeMap<(String, usize), &RawZipEntryLayout> = layouts
        .0
        .as_ref()
        .map(|l| l.entries.iter().map(|(k, v)| (k.clone(), v)).collect())
        .unwrap_or_default();
    let raw_map_b: BTreeMap<(String, usize), &RawZipEntryLayout> = layouts
        .1
        .as_ref()
        .map(|l| l.entries.iter().map(|(k, v)| (k.clone(), v)).collect())
        .unwrap_or_default();

    for key in all_keys {
        match (map_a.get(&key), map_b.get(&key)) {
            (Some((ea, data_a)), None) => {
                only_in_a += 1;
                let is_lambda_pair = has_lambda_token(&ea.name)
                    && only_b_lambda_norm.contains(&normalize_lambda_str(&ea.name));
                let cats = classify_single_entry_categories(&ea.name, data_a, is_lambda_pair);
                let cat = primary_category(&cats);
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
                    category: Some(cat),
                    categories: cats,
                    text_diffs: Vec::new(),
                    remediation: Some(remediation_for_category(cat).to_string()),
                    writer_task: None,
                });
            }
            (None, Some((eb, data_b))) => {
                only_in_b += 1;
                let is_lambda_pair = has_lambda_token(&eb.name)
                    && only_a_lambda_norm.contains(&normalize_lambda_str(&eb.name));
                let cats = classify_single_entry_categories(&eb.name, data_b, is_lambda_pair);
                let cat = primary_category(&cats);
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
                    category: Some(cat),
                    categories: cats,
                    text_diffs: Vec::new(),
                    remediation: Some(remediation_for_category(cat).to_string()),
                    writer_task: None,
                });
            }
            (Some((ea, data_a)), Some((eb, data_b))) => {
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
                    let cats = classify_content_categories(&ea.name, data_a, data_b);
                    let cat = primary_category(&cats);
                    let base_detail = format!(
                        "uncompressed content differs ({} vs {} bytes, crc {:#010x} vs {:#010x})",
                        ea.uncompressed_size, eb.uncompressed_size, ea.crc32, eb.crc32
                    );
                    let (detail, text_diffs, remediation) =
                        build_content_changed_detail_and_remediation(
                            &ea.name,
                            data_a,
                            data_b,
                            base_detail,
                            cat,
                        );
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::ContentChanged,
                        detail,
                        sha256_a: ea.content_sha256.clone().or_else(|| Some(ea.compressed_sha256.clone())),
                        sha256_b: eb.content_sha256.clone().or_else(|| Some(eb.compressed_sha256.clone())),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(ea.index),
                        index_b: Some(eb.index),
                        category: Some(cat),
                        categories: cats,
                        text_diffs,
                        remediation: Some(remediation),
                        writer_task: None,
                    });
                    continue;
                }

                matched_same_content_keys.push(key.clone());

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
                    let cat = if ea.external_attr != eb.external_attr {
                        DiffCategory::Permissions
                    } else {
                        DiffCategory::ContentDiff
                    };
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
                        category: Some(cat),
                        categories: Vec::new(),
                        text_diffs: Vec::new(),
                        remediation: Some(remediation_for_category(cat).to_string()),
                        writer_task: None,
                    });
                }

                if ea.dos_time != eb.dos_time || ea.dos_date != eb.dos_date {
                    timestamp_changed += 1;
                    let cat = DiffCategory::Timestamp;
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
                        category: Some(cat),
                        categories: Vec::new(),
                        text_diffs: Vec::new(),
                        remediation: Some(remediation_for_category(cat).to_string()),
                        writer_task: None,
                    });
                }

                let phys_order_diff = match (raw_map_a.get(&key), raw_map_b.get(&key)) {
                    (Some(ra), Some(rb)) if ra.local_header_order != rb.local_header_order => {
                        Some((ra.local_header_order, rb.local_header_order))
                    }
                    _ => None,
                };

                if ea.index != eb.index {
                    order_changed += 1;
                    let cat = DiffCategory::EntryOrder;
                    let detail = match phys_order_diff {
                        Some((pa, pb)) if pa != ea.index || pb != eb.index => format!(
                            "entry index {} -> {} (physical local-header order {} -> {})",
                            ea.index, eb.index, pa, pb
                        ),
                        _ => format!("entry index {} -> {}", ea.index, eb.index),
                    };
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::OrderChanged,
                        detail,
                        sha256_a: ea.content_sha256.clone(),
                        sha256_b: eb.content_sha256.clone(),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(ea.index),
                        index_b: Some(eb.index),
                        category: Some(cat),
                        categories: Vec::new(),
                        text_diffs: Vec::new(),
                        remediation: Some(remediation_for_category(cat).to_string()),
                        writer_task: None,
                    });
                } else if let Some((pa, pb)) = phys_order_diff {
                    order_changed += 1;
                    let cat = DiffCategory::EntryOrder;
                    diffs.push(ArtifactEntryDiff {
                        path: ea.name.clone(),
                        kind: EntryDiffKind::OrderChanged,
                        detail: format!(
                            "physical local-header entry order {pa} -> {pb} (central directory index {})",
                            ea.index
                        ),
                        sha256_a: ea.content_sha256.clone(),
                        sha256_b: eb.content_sha256.clone(),
                        timestamp_a: Some(ea.timestamp.clone()),
                        timestamp_b: Some(eb.timestamp.clone()),
                        index_a: Some(pa),
                        index_b: Some(pb),
                        category: Some(cat),
                        categories: Vec::new(),
                        text_diffs: Vec::new(),
                        remediation: Some(remediation_for_category(cat).to_string()),
                        writer_task: None,
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }

    if exec_differs {
        if let Some((exec_a, exec_b)) = exec_modes {
            metadata_changed += 1;
            let rel = Path::new(path_a)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path_a.to_string());
            push_exec_mode_diff(&mut diffs, rel, &sha256_a, &sha256_b, exec_a, exec_b);
        }
    }

    // Always inspect container-level structure (executable prefix before first entry, archive comment,
    // padding, and raw container headers on matched entries) even when entry-level diffs already
    // exist (e.g. TimestampChanged), so launcher or container changes are never hidden behind
    // `TimestampOnly` or `OrderOnly`.
    let had_non_container_diffs = !diffs.is_empty();
    let mut container_remediations: Vec<String> = Vec::new();
    if !content_bytes_identical {
        const ARCHIVE: &str = "(archive)";
        let mut prefix_changed = false;

        if let (Some(ref layout_a), Some(ref layout_b)) = layouts {
            if layout_a.prefix != layout_b.prefix {
                prefix_changed = true;
                content_changed += 1;
                let cats =
                    classify_content_categories(ARCHIVE, &layout_a.prefix, &layout_b.prefix);
                let cat = primary_category(&cats);
                let base_detail = format!(
                    "bytes before the first entry differ ({} vs {} bytes, e.g. a launcher stub)",
                    layout_a.prefix.len(),
                    layout_b.prefix.len()
                );
                let (detail, text_diffs, remediation) =
                    build_content_changed_detail_and_remediation(
                        ARCHIVE,
                        &layout_a.prefix,
                        &layout_b.prefix,
                        base_detail,
                        cat,
                    );
                diffs.push(ArtifactEntryDiff {
                    path: ARCHIVE.to_string(),
                    kind: EntryDiffKind::ContentChanged,
                    detail,
                    sha256_a: Some(sha256_prefixed(&layout_a.prefix)),
                    sha256_b: Some(sha256_prefixed(&layout_b.prefix)),
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                    category: Some(cat),
                    categories: cats,
                    text_diffs,
                    remediation: Some(remediation),
                    writer_task: None,
                });
            }

            if layout_a.comment != layout_b.comment {
                push_container_cause_diff(
                    &mut diffs,
                    &mut container_remediations,
                    &mut timestamp_changed,
                    &mut metadata_changed,
                    ARCHIVE.to_string(),
                    format!(
                        "archive comment differs ({} vs {} bytes)",
                        layout_a.comment.len(),
                        layout_b.comment.len()
                    ),
                    ContainerCause::Container,
                );
            }

            if layout_a.padding != layout_b.padding {
                push_container_cause_diff(
                    &mut diffs,
                    &mut container_remediations,
                    &mut timestamp_changed,
                    &mut metadata_changed,
                    ARCHIVE.to_string(),
                    format!(
                        "unreferenced container padding bytes differ ({} vs {} bytes)",
                        total_padding_bytes(&layout_a.padding),
                        total_padding_bytes(&layout_b.padding)
                    ),
                    ContainerCause::Container,
                );
            }
        }

        for key in &matched_same_content_keys {
            let (Some((ea, _)), Some((eb, _))) = (map_a.get(key), map_b.get(key)) else {
                continue;
            };
            if ea.compression_method == eb.compression_method
                && ea.compressed_sha256 != eb.compressed_sha256
            {
                push_container_cause_diff(
                    &mut diffs,
                    &mut container_remediations,
                    &mut timestamp_changed,
                    &mut metadata_changed,
                    ea.name.clone(),
                    format!(
                        "compressed stream differs with identical content (method {}, {} vs {} compressed bytes): different compression level or deflater",
                        ea.compression_method, ea.compressed_size, eb.compressed_size
                    ),
                    ContainerCause::Container,
                );
            }
            if let (Some(ra), Some(rb)) = (raw_map_a.get(key), raw_map_b.get(key)) {
                let mut raw_diffs = Vec::new();
                push_matched_raw_entry_diff(&mut raw_diffs, &ea.name, ra, rb, true);
                for (p, d, c) in raw_diffs {
                    push_container_cause_diff(
                        &mut diffs,
                        &mut container_remediations,
                        &mut timestamp_changed,
                        &mut metadata_changed,
                        p,
                        d,
                        c,
                    );
                }
            }
        }

        // Fallback when no entry-level, prefix, or non-timestamp container diff explained the
        // byte mismatch (e.g. timestamp extra fields with identical DOS time, or ZIP64/unexplained).
        if diffs.is_empty() {
            for (path, detail, cause) in
                archive_container_differences(bytes_a, bytes_b, &entries_a, &entries_b)
            {
                push_container_cause_diff(
                    &mut diffs,
                    &mut container_remediations,
                    &mut timestamp_changed,
                    &mut metadata_changed,
                    path,
                    detail,
                    cause,
                );
            }
        }

        if had_non_container_diffs || prefix_changed {
            // Preserve entry/prefix remediations alongside any container-level ones.
            container_remediations.clear();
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
    let (categories, mut remediations, writer_attribution, total_diffs, truncated) =
        finalize_diff_metadata(&mut diffs, (path_a, path_b), writers, max_entries);
    if !container_remediations.is_empty() {
        // Only container-level causes exist; their specific remediations replace the generic ones.
        remediations = container_remediations;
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
        categories,
        remediations,
        writer_attribution,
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

fn unix_exec_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o111)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn diff_regular_files(
    path_a: &Path,
    bytes_a: &[u8],
    path_b: &Path,
    bytes_b: &[u8],
    max_entries: usize,
    writers: Option<&BTreeMap<String, String>>,
) -> ArtifactDiffReport {
    let sha256_a = sha256_prefixed(bytes_a);
    let sha256_b = sha256_prefixed(bytes_b);
    let exec_a = unix_exec_mode(path_a);
    let exec_b = unix_exec_mode(path_b);
    let exec_differs = matches!((exec_a, exec_b), (Some(a), Some(b)) if a != b);
    let content_identical = bytes_a == bytes_b;
    let bytes_identical = content_identical && !exec_differs;

    let rel = path_a
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_a.to_string_lossy().into_owned());

    let mut diffs = Vec::new();
    let mut content_changed = 0usize;
    let mut metadata_changed = 0usize;

    if !content_identical {
        content_changed = 1;
        let cats = classify_content_categories(&rel, bytes_a, bytes_b);
        let cat = primary_category(&cats);
        let (detail, text_diffs, remediation) = build_content_changed_detail_and_remediation(
            &rel,
            bytes_a,
            bytes_b,
            describe_file_diff(bytes_a, bytes_b),
            cat,
        );
        diffs.push(ArtifactEntryDiff {
            path: rel.clone(),
            kind: EntryDiffKind::ContentChanged,
            detail,
            sha256_a: Some(sha256_a.clone()),
            sha256_b: Some(sha256_b.clone()),
            timestamp_a: None,
            timestamp_b: None,
            index_a: None,
            index_b: None,
            category: Some(cat),
            categories: cats,
            text_diffs,
            remediation: Some(remediation),
            writer_task: None,
        });
    }

    if exec_differs {
        metadata_changed = 1;
        push_exec_mode_diff(&mut diffs, rel, &sha256_a, &sha256_b, exec_a, exec_b);
    }

    let kind = classify_diff_kind(0, 0, content_changed, 0, 0, metadata_changed);

    let path_a_str = path_a.to_string_lossy();
    let path_b_str = path_b.to_string_lossy();
    let (categories, remediations, writer_attribution, total_diffs, truncated) =
        finalize_diff_metadata(&mut diffs, (&path_a_str, &path_b_str), writers, max_entries);

    let summary = format_summary(kind, "file", 0, 0, content_changed, 0, 0, metadata_changed);

    ArtifactDiffReport {
        path_a: path_a_str.into_owned(),
        path_b: path_b_str.into_owned(),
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
        metadata_changed,
        total_diffs,
        truncated,
        entry_diffs: diffs,
        summary,
        categories,
        remediations,
        writer_attribution,
    }
}

#[derive(Clone, Debug)]
enum DirEntryValue {
    File {
        path: std::path::PathBuf,
        sha256: String,
        exec_mode: Option<u32>,
    },
    Symlink {
        target: String,
        sha256: String,
    },
    Special {
        kind: &'static str,
        sha256: String,
    },
}

impl DirEntryValue {
    fn kind_tag(&self) -> &'static str {
        match self {
            Self::File { .. } => "file",
            Self::Symlink { .. } => "symlink",
            Self::Special { .. } => "special",
        }
    }

    fn sha256(&self) -> &str {
        match self {
            Self::File { sha256, .. }
            | Self::Symlink { sha256, .. }
            | Self::Special { sha256, .. } => sha256,
        }
    }
}

fn classify_symlink_single_categories(target: &str, is_lambda_pair: bool) -> Vec<DiffCategory> {
    if is_lambda_pair {
        return vec![DiffCategory::LambdaNumbering];
    }
    let mut cats = BTreeSet::new();
    let owned = target.to_string();
    let one = std::slice::from_ref(&owned);
    if has_absolute_path_token(target) || has_embedded_absolute_path(one) {
        cats.insert(DiffCategory::EmbeddedAbsolutePath);
    }
    if has_embedded_hostname_or_user(one) {
        cats.insert(DiffCategory::EmbeddedHostnameOrUser);
    }
    if cats.is_empty() {
        cats.insert(DiffCategory::ContentDiff);
    }
    let mut out: Vec<DiffCategory> = cats.into_iter().collect();
    out.sort_by_key(|c| category_severity(*c));
    out
}

fn classify_symlink_pair_categories(target_a: &str, target_b: &str) -> Vec<DiffCategory> {
    let mut cats = BTreeSet::new();
    for target in [target_a, target_b] {
        let owned = target.to_string();
        let one = std::slice::from_ref(&owned);
        if has_absolute_path_token(target) || has_embedded_absolute_path(one) {
            cats.insert(DiffCategory::EmbeddedAbsolutePath);
        }
        if has_embedded_hostname_or_user(one) {
            cats.insert(DiffCategory::EmbeddedHostnameOrUser);
        }
    }
    if cats.is_empty() {
        cats.insert(DiffCategory::ContentDiff);
    }
    let mut out: Vec<DiffCategory> = cats.into_iter().collect();
    out.sort_by_key(|c| category_severity(*c));
    out
}

fn collect_rel_segments(rel: &Path) -> Vec<OsString> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect()
}

fn format_rel_segments(segments: &[OsString]) -> String {
    segments
        .iter()
        .map(|seg| seg.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_directory_entries(
    root: &Path,
) -> Result<(BTreeMap<Vec<OsString>, DirEntryValue>, String)> {
    let mut entries = BTreeMap::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.with_context(|| format!("failed walking '{}'", root.display()))?;
        let ft = entry.file_type();
        if ft.is_dir() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .with_context(|| format!("failed stripping prefix '{}'", root.display()))?;
        let segments = collect_rel_segments(rel);
        if segments.is_empty() {
            continue;
        }
        if ft.is_file() {
            let bytes = fs::read(entry.path())
                .with_context(|| format!("failed to read '{}'", entry.path().display()))?;
            let digest = sha256_prefixed(&bytes);
            let exec_mode = unix_exec_mode(entry.path());
            entries.insert(
                segments,
                DirEntryValue::File {
                    path: entry.path().to_path_buf(),
                    sha256: digest,
                    exec_mode,
                },
            );
        } else if ft.is_symlink() {
            let link_target = fs::read_link(entry.path())
                .with_context(|| format!("failed to read symlink '{}'", entry.path().display()))?;
            let target_str = link_target.to_string_lossy().into_owned();
            let mut tagged = b"symlink\0".to_vec();
            tagged.extend_from_slice(link_target.as_os_str().as_encoded_bytes());
            let digest = sha256_prefixed(&tagged);
            entries.insert(
                segments,
                DirEntryValue::Symlink {
                    target: target_str,
                    sha256: digest,
                },
            );
        } else {
            let kind = "non-regular entry";
            let mut tagged = b"special\0".to_vec();
            tagged.extend_from_slice(kind.as_bytes());
            let digest = sha256_prefixed(&tagged);
            entries.insert(
                segments,
                DirEntryValue::Special {
                    kind,
                    sha256: digest,
                },
            );
        }
    }

    let mut tree_hasher = Sha256::new();
    for (segments, item) in &entries {
        tree_hasher.update((segments.len() as u64).to_le_bytes());
        for seg in segments {
            let bytes = seg.as_encoded_bytes();
            tree_hasher.update((bytes.len() as u64).to_le_bytes());
            tree_hasher.update(bytes);
        }
        tree_hasher.update(b"\0");
        tree_hasher.update(item.kind_tag().as_bytes());
        tree_hasher.update(b"\0");
        tree_hasher.update(item.sha256().as_bytes());
        if let DirEntryValue::File {
            exec_mode: Some(mode),
            ..
        } = item
        {
            tree_hasher.update(b"\0");
            tree_hasher.update(mode.to_le_bytes());
        }
        tree_hasher.update(b"\n");
    }
    let tree_sha = format!("sha256:{}", hex::encode(tree_hasher.finalize()));
    Ok((entries, tree_sha))
}

fn diff_directories(
    path_a: &Path,
    path_b: &Path,
    max_entries: usize,
    writers: Option<&BTreeMap<String, String>>,
) -> Result<ArtifactDiffReport> {
    let (files_a, sha256_a) = collect_directory_entries(path_a)?;
    let (files_b, sha256_b) = collect_directory_entries(path_b)?;

    let all_paths: BTreeSet<Vec<OsString>> = files_a.keys().chain(files_b.keys()).cloned().collect();

    let mut only_a_lambda_norm = BTreeSet::new();
    let mut only_b_lambda_norm = BTreeSet::new();
    for segments in &all_paths {
        let rel = format_rel_segments(segments);
        match (files_a.get(segments), files_b.get(segments)) {
            (Some(_), None) if has_lambda_token(&rel) => {
                only_a_lambda_norm.insert(normalize_lambda_str(&rel));
            }
            (None, Some(_)) if has_lambda_token(&rel) => {
                only_b_lambda_norm.insert(normalize_lambda_str(&rel));
            }
            _ => {}
        }
    }

    let mut diffs = Vec::new();
    let mut only_in_a = 0usize;
    let mut only_in_b = 0usize;
    let mut content_changed = 0usize;
    let mut timestamp_changed = 0usize;
    let mut order_changed = 0usize;
    let mut metadata_changed = 0usize;

    for segments in all_paths {
        let rel = format_rel_segments(&segments);
        match (files_a.get(&segments), files_b.get(&segments)) {
            (Some(item_a), None) => {
                only_in_a += 1;
                let is_lambda_pair = has_lambda_token(&rel)
                    && only_b_lambda_norm.contains(&normalize_lambda_str(&rel));
                let (detail, cats, text_diffs) = match item_a {
                    DirEntryValue::File { path: full_a, .. } => {
                        let bytes_a = fs::read(full_a).unwrap_or_default();
                        let size = bytes_a.len() as u64;
                        let cats =
                            classify_single_entry_categories(&rel, &bytes_a, is_lambda_pair);
                        (
                            format!("only in A (size={size} bytes)"),
                            cats,
                            Vec::new(),
                        )
                    }
                    DirEntryValue::Symlink { target, .. } => {
                        let cats = classify_symlink_single_categories(target, is_lambda_pair);
                        (
                            format!("only in A (symlink -> '{target}')"),
                            cats,
                            vec![format!("-{target}")],
                        )
                    }
                    DirEntryValue::Special { kind, .. } => (
                        format!("only in A ({kind})"),
                        vec![DiffCategory::ContentDiff],
                        Vec::new(),
                    ),
                };
                let cat = primary_category(&cats);
                diffs.push(ArtifactEntryDiff {
                    path: rel,
                    kind: EntryDiffKind::OnlyInA,
                    detail,
                    sha256_a: Some(item_a.sha256().to_string()),
                    sha256_b: None,
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                    category: Some(cat),
                    categories: cats,
                    text_diffs,
                    remediation: Some(remediation_for_category(cat).to_string()),
                    writer_task: None,
                });
            }
            (None, Some(item_b)) => {
                only_in_b += 1;
                let is_lambda_pair = has_lambda_token(&rel)
                    && only_a_lambda_norm.contains(&normalize_lambda_str(&rel));
                let (detail, cats, text_diffs) = match item_b {
                    DirEntryValue::File { path: full_b, .. } => {
                        let bytes_b = fs::read(full_b).unwrap_or_default();
                        let size = bytes_b.len() as u64;
                        let cats =
                            classify_single_entry_categories(&rel, &bytes_b, is_lambda_pair);
                        (
                            format!("only in B (size={size} bytes)"),
                            cats,
                            Vec::new(),
                        )
                    }
                    DirEntryValue::Symlink { target, .. } => {
                        let cats = classify_symlink_single_categories(target, is_lambda_pair);
                        (
                            format!("only in B (symlink -> '{target}')"),
                            cats,
                            vec![format!("+{target}")],
                        )
                    }
                    DirEntryValue::Special { kind, .. } => (
                        format!("only in B ({kind})"),
                        vec![DiffCategory::ContentDiff],
                        Vec::new(),
                    ),
                };
                let cat = primary_category(&cats);
                diffs.push(ArtifactEntryDiff {
                    path: rel,
                    kind: EntryDiffKind::OnlyInB,
                    detail,
                    sha256_a: None,
                    sha256_b: Some(item_b.sha256().to_string()),
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                    category: Some(cat),
                    categories: cats,
                    text_diffs,
                    remediation: Some(remediation_for_category(cat).to_string()),
                    writer_task: None,
                });
            }
            (
                Some(DirEntryValue::File {
                    path: full_a,
                    sha256: ha,
                    exec_mode: ea,
                }),
                Some(DirEntryValue::File {
                    path: full_b,
                    sha256: hb,
                    exec_mode: eb,
                }),
            ) => {
                let exec_differs = matches!((ea, eb), (Some(a), Some(b)) if a != b);
                if ha == hb && !exec_differs {
                    continue;
                }
                if exec_differs {
                    metadata_changed += 1;
                    diffs.push(ArtifactEntryDiff {
                        path: rel.clone(),
                        kind: EntryDiffKind::MetadataChanged,
                        detail: format!(
                            "executable permissions differ ({:#05o} vs {:#05o})",
                            ea.unwrap_or(0),
                            eb.unwrap_or(0)
                        ),
                        sha256_a: Some(ha.clone()),
                        sha256_b: Some(hb.clone()),
                        timestamp_a: None,
                        timestamp_b: None,
                        index_a: None,
                        index_b: None,
                        category: Some(DiffCategory::Permissions),
                        categories: vec![DiffCategory::Permissions],
                        text_diffs: Vec::new(),
                        remediation: Some(
                            remediation_for_category(DiffCategory::Permissions).to_string(),
                        ),
                        writer_task: None,
                    });
                }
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
                        writers,
                        None,
                    )?;
                    only_in_a += sub.only_in_a;
                    only_in_b += sub.only_in_b;
                    content_changed += sub.content_changed;
                    timestamp_changed += sub.timestamp_changed;
                    order_changed += sub.order_changed;
                    metadata_changed += sub.metadata_changed;
                    for mut d in sub.entry_diffs {
                        let inner_writer = d.writer_task.clone();
                        d.path = format!("{rel}!/ {}", d.path).replace("!/ ", "!/");
                        if d.writer_task.is_none() {
                            d.writer_task = resolve_writer_for_path(&d.path, (&rel, &rel), writers)
                                .or(inner_writer);
                        }
                        diffs.push(d);
                    }
                } else {
                    content_changed += 1;
                    let cats = classify_content_categories(&rel, &bytes_a, &bytes_b);
                    let cat = primary_category(&cats);
                    let (detail, text_diffs, remediation) =
                        build_content_changed_detail_and_remediation(
                            &rel,
                            &bytes_a,
                            &bytes_b,
                            describe_file_diff(&bytes_a, &bytes_b),
                            cat,
                        );
                    diffs.push(ArtifactEntryDiff {
                        path: rel,
                        kind: EntryDiffKind::ContentChanged,
                        detail,
                        sha256_a: Some(ha.clone()),
                        sha256_b: Some(hb.clone()),
                        timestamp_a: None,
                        timestamp_b: None,
                        index_a: None,
                        index_b: None,
                        category: Some(cat),
                        categories: cats,
                        text_diffs,
                        remediation: Some(remediation),
                        writer_task: None,
                    });
                }
            }
            (
                Some(DirEntryValue::Symlink {
                    target: ta,
                    sha256: ha,
                }),
                Some(DirEntryValue::Symlink {
                    target: tb,
                    sha256: hb,
                }),
            ) => {
                if ta == tb {
                    continue;
                }
                content_changed += 1;
                let cats = classify_symlink_pair_categories(ta, tb);
                let cat = primary_category(&cats);
                diffs.push(ArtifactEntryDiff {
                    path: rel,
                    kind: EntryDiffKind::ContentChanged,
                    detail: format!("symlink target differs: '{ta}' vs '{tb}'"),
                    sha256_a: Some(ha.clone()),
                    sha256_b: Some(hb.clone()),
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                    category: Some(cat),
                    categories: cats,
                    text_diffs: vec![format!("-{ta}"), format!("+{tb}")],
                    remediation: Some(remediation_for_category(cat).to_string()),
                    writer_task: None,
                });
            }
            (Some(item_a), Some(item_b)) => {
                if item_a.kind_tag() == item_b.kind_tag() && item_a.sha256() == item_b.sha256() {
                    continue;
                }
                content_changed += 1;
                let (detail, cats, text_diffs) = match (item_a, item_b) {
                    (DirEntryValue::Symlink { target, .. }, DirEntryValue::File { .. }) => (
                        format!("entry type differs (first is symlink -> '{target}', second is regular file)"),
                        classify_symlink_single_categories(target, false),
                        vec![format!("-{target}")],
                    ),
                    (DirEntryValue::File { .. }, DirEntryValue::Symlink { target, .. }) => (
                        format!("entry type differs (first is regular file, second is symlink -> '{target}')"),
                        classify_symlink_single_categories(target, false),
                        vec![format!("+{target}")],
                    ),
                    _ => (
                        format!(
                            "entry type differs ({} vs {})",
                            item_a.kind_tag(),
                            item_b.kind_tag()
                        ),
                        vec![DiffCategory::ContentDiff],
                        Vec::new(),
                    ),
                };
                let cat = primary_category(&cats);
                diffs.push(ArtifactEntryDiff {
                    path: rel,
                    kind: EntryDiffKind::ContentChanged,
                    detail,
                    sha256_a: Some(item_a.sha256().to_string()),
                    sha256_b: Some(item_b.sha256().to_string()),
                    timestamp_a: None,
                    timestamp_b: None,
                    index_a: None,
                    index_b: None,
                    category: Some(cat),
                    categories: cats,
                    text_diffs,
                    remediation: Some(remediation_for_category(cat).to_string()),
                    writer_task: None,
                });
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
    let path_a_str = path_a.to_string_lossy();
    let path_b_str = path_b.to_string_lossy();
    let (categories, remediations, writer_attribution, total_diffs, truncated) =
        finalize_diff_metadata(&mut diffs, (&path_a_str, &path_b_str), writers, max_entries);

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
        path_a: path_a_str.into_owned(),
        path_b: path_b_str.into_owned(),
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
        categories,
        remediations,
        writer_attribution,
    })
}

/// Compare two artifacts (ZIP/JAR/WHL archives, regular files, or directories) and classify
/// whether differences are byte-identical, timestamp-only, order-only, metadata-only, or content diffs.
pub fn diff_artifacts(
    path_a: &Path,
    path_b: &Path,
    max_entries: usize,
) -> Result<ArtifactDiffReport> {
    diff_artifacts_with_writers(path_a, path_b, max_entries, None)
}

/// Compare two artifacts with optional Gradle/build `artifactWriters` manifest attribution.
pub fn diff_artifacts_with_writers(
    path_a: &Path,
    path_b: &Path,
    max_entries: usize,
    writers_manifest: Option<&Path>,
) -> Result<ArtifactDiffReport> {
    if !path_a.exists() {
        bail!("artifact A does not exist: '{}'", path_a.display());
    }
    if !path_b.exists() {
        bail!("artifact B does not exist: '{}'", path_b.display());
    }

    let writers = writers_manifest
        .map(load_artifact_writers_manifest)
        .transpose()?;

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
        return diff_directories(path_a, path_b, max_entries, writers.as_ref());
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
            writers.as_ref(),
            Some((unix_exec_mode(path_a), unix_exec_mode(path_b))),
        )
    } else {
        Ok(diff_regular_files(
            path_a,
            &bytes_a,
            path_b,
            &bytes_b,
            max_entries,
            writers.as_ref(),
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

    fn single_entry_spec(deflate: bool) -> ZipSpec<'static> {
        ZipSpec {
            name: "app/Main.class",
            data: b"\xCA\xFE\xBA\xBEsame-bytes-same-bytes",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate,
        }
    }

    #[test]
    fn diff_archives_archive_comment_only_is_not_identical() {
        let dir = tempdir().unwrap();
        let plain = build_zip(&[single_entry_spec(true)]);
        let mut commented = plain.clone();
        let comment = b"built on host-42";
        let len = commented.len();
        commented[len - 2..].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        commented.extend_from_slice(comment);
        let a = dir.path().join("a.jar");
        let b = dir.path().join("b.jar");
        let a2 = dir.path().join("a2.jar");
        fs::write(&a, &plain).unwrap();
        fs::write(&b, &commented).unwrap();
        fs::write(&a2, &plain).unwrap();

        let r = diff_artifacts(&a, &b, 50).unwrap();
        assert!(!r.bytes_identical);
        assert_ne!(r.kind, ArtifactDiffKind::Identical);
        assert_eq!(r.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(r.content_changed, 0);
        assert!(r.total_diffs >= 1);
        assert!(r
            .entry_diffs
            .iter()
            .any(|d| d.detail.starts_with("archive_container: archive comment differs")));
        assert!(r.remediations.iter().any(|m| m.contains("container level")));

        // Identical bytes stay identical, with no container findings.
        let same = diff_artifacts(&a, &a2, 50).unwrap();
        assert!(same.bytes_identical);
        assert_eq!(same.kind, ArtifactDiffKind::Identical);
        assert_eq!(same.total_diffs, 0);

        // The same invariant holds for archives nested in directories.
        let da = dir.path().join("da");
        let db = dir.path().join("db");
        fs::create_dir_all(&da).unwrap();
        fs::create_dir_all(&db).unwrap();
        fs::write(da.join("lib.jar"), &plain).unwrap();
        fs::write(db.join("lib.jar"), &commented).unwrap();
        let rd = diff_artifacts(&da, &db, 50).unwrap();
        assert!(!rd.bytes_identical);
        assert_ne!(rd.kind, ArtifactDiffKind::Identical);
    }

    #[test]
    fn diff_archives_stored_vs_deflated_same_content_is_metadata_only() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jar");
        let b = dir.path().join("b.jar");
        fs::write(&a, build_zip(&[single_entry_spec(true)])).unwrap();
        fs::write(&b, build_zip(&[single_entry_spec(false)])).unwrap();
        let r = diff_artifacts(&a, &b, 50).unwrap();
        assert!(!r.bytes_identical);
        assert_eq!(r.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(r.content_changed, 0);
        assert_eq!(r.metadata_changed, 1);
        assert!(r.entry_diffs[0].detail.contains("compression=8->0"));
    }

    #[test]
    fn archive_container_differences_never_empty_for_unexplained_bytes() {
        let plain = build_zip(&[single_entry_spec(false)]);
        let entries = read_zip_entries_with_data(&plain).unwrap();
        // Same parsed entries and layout, but the caller says the bytes differ.
        let out = archive_container_differences(&plain, &plain, &entries, &entries);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].2, ContainerCause::Unexplained);
        assert_eq!(out[0].2.label(), "unexplained_byte_difference");
    }

    /// Wraps manifest lines at 72 bytes with `\r\n ` continuations, as `java.util.jar.Manifest` does.
    fn wrap_manifest(lines: &[&str]) -> String {
        let mut out = String::new();
        for line in lines {
            let bytes = line.as_bytes();
            out.push_str(std::str::from_utf8(&bytes[..bytes.len().min(72)]).unwrap());
            let mut pos = 72;
            while pos < bytes.len() {
                let end = (pos + 71).min(bytes.len());
                out.push_str("\r\n ");
                out.push_str(std::str::from_utf8(&bytes[pos..end]).unwrap());
                pos = end;
            }
            out.push_str("\r\n");
        }
        out
    }

    const SHARED_ROOT: &str = "/work/ci/agents/runner-01/workspace/project-alpha/modules/core-library";

    fn manifest_with(suffix: &str, time: &str) -> String {
        wrap_manifest(&[
            "Manifest-Version: 1.0",
            &format!("Build-Time: {time}"),
            &format!("Build-Dir: {SHARED_ROOT}/{suffix}"),
        ])
    }

    #[test]
    fn wrapped_manifest_path_with_shared_prefix_is_embedded_absolute_path_and_timestamp() {
        let man_a = manifest_with("checkout-a", "2026-12-13T01:00:00Z");
        let man_b = manifest_with("checkout-b", "2026-12-13T02:00:00Z");
        // The differing physical lines are only the continuations, which do not start at the root.
        let first_lines_a: Vec<&str> = man_a.lines().filter(|l| l.starts_with("Build-Dir")).collect();
        let first_lines_b: Vec<&str> = man_b.lines().filter(|l| l.starts_with("Build-Dir")).collect();
        assert_eq!(first_lines_a, first_lines_b);

        let spec = |data: &'static [u8]| ZipSpec {
            name: "META-INF/MANIFEST.MF",
            data,
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: true,
        };
        let a_bytes: &'static [u8] = Box::leak(man_a.into_bytes().into_boxed_slice());
        let b_bytes: &'static [u8] = Box::leak(man_b.into_bytes().into_boxed_slice());
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jar");
        let b = dir.path().join("b.jar");
        fs::write(&a, build_zip(&[spec(a_bytes)])).unwrap();
        fs::write(&b, build_zip(&[spec(b_bytes)])).unwrap();

        let r = diff_artifacts(&a, &b, 50).unwrap();
        assert_eq!(r.content_changed, 1);
        let entry = &r.entry_diffs[0];
        assert_eq!(entry.category, Some(DiffCategory::EmbeddedAbsolutePath));
        assert!(entry.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(entry.categories.contains(&DiffCategory::Timestamp));
        assert!(r.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(r.categories.contains(&DiffCategory::Timestamp));

        // The root-search helper sees the unwrapped attribute in the archive.
        let hits = find_root_occurrences(&a, &format!("{SHARED_ROOT}/checkout-a")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry, "a.jar!/META-INF/MANIFEST.MF");
        assert!(hits[0].line.starts_with("Build-Dir: "));
        assert!(find_root_occurrences(&b, &format!("{SHARED_ROOT}/checkout-a"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn plain_properties_file_with_absolute_path_is_detected() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.properties");
        let b = dir.path().join("b.properties");
        fs::write(&a, "name=demo\noutput.dir=/opt/build/agent7/out\n").unwrap();
        fs::write(&b, "name=demo\noutput.dir=/opt/build/agent8/out\n").unwrap();
        let r = diff_artifacts(&a, &b, 50).unwrap();
        assert_eq!(r.entry_diffs[0].category, Some(DiffCategory::EmbeddedAbsolutePath));
        assert_eq!(r.entry_diffs[0].categories, vec![DiffCategory::EmbeddedAbsolutePath]);
        let hits = find_root_occurrences(&a, "/opt/build/agent7").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, "output.dir=/opt/build/agent7/out");
    }

    #[test]
    fn absolute_path_token_detection() {
        assert!(has_absolute_path_token("Build-Dir: /a/b"));
        assert!(has_absolute_path_token("dir=C:\\work\\x"));
        assert!(!has_absolute_path_token("Class-Path: lib/a.jar lib/b.jar"));
        assert!(!has_absolute_path_token("url=https://example.org"));
        assert!(!has_absolute_path_token("ratio 1/2"));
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

    #[test]
    fn classifies_all_eight_diff_categories_and_remediations() {
        let dir = tempdir().unwrap();

        let base_entry = ZipSpec {
            name: "app.properties",
            data: b"k=v\n",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: true,
        };
        let second_entry = ZipSpec {
            name: "other.txt",
            data: b"ok\n",
            ..base_entry
        };

        // 1. EntryOrder
        let jar_a = dir.path().join("a.jar");
        let jar_order = dir.path().join("order.jar");
        fs::write(&jar_a, build_zip(&[base_entry, second_entry])).unwrap();
        fs::write(&jar_order, build_zip(&[second_entry, base_entry])).unwrap();
        let r_order = diff_artifacts(&jar_a, &jar_order, 50).unwrap();
        assert!(r_order.categories.contains(&DiffCategory::EntryOrder));
        assert!(r_order
            .entry_diffs
            .iter()
            .all(|d| d.category == Some(DiffCategory::EntryOrder)));
        assert_eq!(
            r_order.remediations,
            vec![remediation_for_category(DiffCategory::EntryOrder).to_string()]
        );

        // 2. Timestamp (ZIP mtime + Properties.store() date comment + Built-Date/ISO)
        let jar_ts = dir.path().join("ts.jar");
        fs::write(
            &jar_ts,
            build_zip(&[
                ZipSpec {
                    dos_time: 0x1000,
                    ..base_entry
                },
                second_entry,
            ]),
        )
        .unwrap();
        let r_ts = diff_artifacts(&jar_a, &jar_ts, 50).unwrap();
        assert_eq!(r_ts.categories, vec![DiffCategory::Timestamp]);

        let props_a = dir.path().join("p_a.properties");
        let props_b = dir.path().join("p_b.properties");
        fs::write(
            &props_a,
            "#Generated\n#Thu Dec 10 04:06:21 UTC 2026\nBuilt-Date: 2026-12-10T04:06:21Z\nkey=value\n",
        )
        .unwrap();
        fs::write(
            &props_b,
            "#Generated\n#Fri Dec 11 05:07:22 PST 2026\nBuilt-Date: 2026-12-11T05:07:22Z\nkey=value\n",
        )
        .unwrap();
        let r_props_ts = diff_artifacts(&props_a, &props_b, 50).unwrap();
        assert_eq!(r_props_ts.categories, vec![DiffCategory::Timestamp]);
        assert_eq!(
            r_props_ts.entry_diffs[0].category,
            Some(DiffCategory::Timestamp)
        );

        // 3. Permissions
        let jar_perm = dir.path().join("perm.jar");
        fs::write(
            &jar_perm,
            build_zip(&[
                ZipSpec {
                    external_attr: 0o100755 << 16,
                    ..base_entry
                },
                second_entry,
            ]),
        )
        .unwrap();
        let r_perm = diff_artifacts(&jar_a, &jar_perm, 50).unwrap();
        assert_eq!(r_perm.categories, vec![DiffCategory::Permissions]);
        assert_eq!(r_perm.entry_diffs[0].category, Some(DiffCategory::Permissions));

        // 4. EmbeddedAbsolutePath
        let path_a = dir.path().join("path_a.txt");
        let path_b = dir.path().join("path_b.txt");
        fs::write(&path_a, "source=/Users/alice/repo/Main.java\n").unwrap();
        fs::write(&path_b, "source=/home/bob/repo/Main.java\n").unwrap();
        let r_path = diff_artifacts(&path_a, &path_b, 50).unwrap();
        assert_eq!(r_path.categories, vec![DiffCategory::EmbeddedAbsolutePath]);

        // 5. EmbeddedHostnameOrUser
        let host_a = dir.path().join("host_a.mf");
        let host_b = dir.path().join("host_b.mf");
        fs::write(&host_a, "Manifest-Version: 1.0\nBuilt-By: alice\nBuild-Host: ci-01\n").unwrap();
        fs::write(&host_b, "Manifest-Version: 1.0\nBuilt-By: bob\nBuild-Host: ci-02\n").unwrap();
        let r_host = diff_artifacts(&host_a, &host_b, 50).unwrap();
        assert_eq!(
            r_host.categories,
            vec![DiffCategory::EmbeddedHostnameOrUser]
        );

        // 6. ReorderedLines
        let lines_a = dir.path().join("lines_a.txt");
        let lines_b = dir.path().join("lines_b.txt");
        fs::write(&lines_a, "com.example.Alpha\ncom.example.Beta\ncom.example.Gamma\n").unwrap();
        fs::write(&lines_b, "com.example.Gamma\ncom.example.Alpha\ncom.example.Beta\n").unwrap();
        let r_lines = diff_artifacts(&lines_a, &lines_b, 50).unwrap();
        assert_eq!(r_lines.categories, vec![DiffCategory::ReorderedLines]);

        // 7. LambdaNumbering (both content and entry name)
        let lam_a = dir.path().join("lam_a.jar");
        let lam_b = dir.path().join("lam_b.jar");
        fs::write(
            &lam_a,
            build_zip(&[
                ZipSpec {
                    name: "pkg/Foo$$Lambda$1.class",
                    data: b"class Foo$$Lambda$1",
                    ..base_entry
                },
                ZipSpec {
                    name: "pkg/Dump.txt",
                    data: b"call pkg.Foo$$Lambda$3.apply",
                    ..base_entry
                },
            ]),
        )
        .unwrap();
        fs::write(
            &lam_b,
            build_zip(&[
                ZipSpec {
                    name: "pkg/Foo$$Lambda$12.class",
                    data: b"class Foo$$Lambda$12",
                    ..base_entry
                },
                ZipSpec {
                    name: "pkg/Dump.txt",
                    data: b"call pkg.Foo$$Lambda$42.apply",
                    ..base_entry
                },
            ]),
        )
        .unwrap();
        let r_lam = diff_artifacts(&lam_a, &lam_b, 50).unwrap();
        assert_eq!(r_lam.categories, vec![DiffCategory::LambdaNumbering]);
        assert!(r_lam
            .entry_diffs
            .iter()
            .all(|d| d.category == Some(DiffCategory::LambdaNumbering)));

        // 8. ContentDiff
        let raw_a = dir.path().join("raw_a.bin");
        let raw_b = dir.path().join("raw_b.bin");
        fs::write(&raw_a, [0x01, 0x02, 0x03, 0x04]).unwrap();
        fs::write(&raw_b, [0x01, 0x02, 0x99, 0x04]).unwrap();
        let r_raw = diff_artifacts(&raw_a, &raw_b, 50).unwrap();
        assert_eq!(r_raw.categories, vec![DiffCategory::ContentDiff]);
    }

    #[test]
    fn read_zip_entries_with_data_and_writers_manifest_attribution() {
        let dir = tempdir().unwrap();

        let jar_a = dir.path().join("app-a.jar");
        let jar_b = dir.path().join("app-b.jar");
        let specs_a = [
            ZipSpec {
                name: "com/acme/Gen.class",
                data: b"\xCA\xFE\xBA\xBEv1",
                dos_time: 0x0800,
                dos_date: 0x5821,
                external_attr: 0o100644 << 16,
                deflate: true,
            },
            ZipSpec {
                name: "META-INF/MANIFEST.MF",
                data: b"Manifest-Version: 1.0\n",
                dos_time: 0x0800,
                dos_date: 0x5821,
                external_attr: 0o100644 << 16,
                deflate: false,
            },
        ];
        let specs_b = [
            ZipSpec {
                data: b"\xCA\xFE\xBA\xBEv2",
                ..specs_a[0]
            },
            specs_a[1],
        ];
        let bytes_a = build_zip(&specs_a);
        let bytes_b = build_zip(&specs_b);
        fs::write(&jar_a, &bytes_a).unwrap();
        fs::write(&jar_b, &bytes_b).unwrap();

        let entries_with_data = read_zip_entries_with_data(&bytes_a).unwrap();
        assert_eq!(entries_with_data.len(), 2);
        assert_eq!(entries_with_data[0].0.name, "com/acme/Gen.class");
        assert_eq!(entries_with_data[0].1, b"\xCA\xFE\xBA\xBEv1");
        assert_eq!(entries_with_data[1].0.name, "META-INF/MANIFEST.MF");
        assert_eq!(entries_with_data[1].1, b"Manifest-Version: 1.0\n");

        // Manifest format 1: artifactWriters map
        let manifest_1 = dir.path().join("writers1.json");
        fs::write(
            &manifest_1,
            r#"{"artifactWriters": {"build/classes/java/main/com/acme/Gen.class": ":compileJava"}}"#,
        )
        .unwrap();
        let report_1 =
            diff_artifacts_with_writers(&jar_a, &jar_b, 50, Some(&manifest_1)).unwrap();
        assert_eq!(
            report_1.writer_attribution.get("com/acme/Gen.class").map(String::as_str),
            Some(":compileJava")
        );
        assert_eq!(
            report_1.entry_diffs[0].writer_task.as_deref(),
            Some(":compileJava")
        );

        // Manifest format 2: tasks array
        let manifest_2 = dir.path().join("writers2.json");
        fs::write(
            &manifest_2,
            r#"{"tasks": [{"taskPath": ":generateCode", "outputs": ["com/acme/Gen.class"]}]}"#,
        )
        .unwrap();
        let report_2 =
            diff_artifacts_with_writers(&jar_a, &jar_b, 50, Some(&manifest_2)).unwrap();
        assert_eq!(
            report_2.writer_attribution.get("com/acme/Gen.class").map(String::as_str),
            Some(":generateCode")
        );
    }

    #[test]
    fn strips_unix_time_and_owner_fields_only() {
        let mut extra = vec![1, 0, 1, 0, 9];
        for tag in [0x5855u16, 0x7855, 0x7875, 0x5455, 0x000a] {
            extra.extend(tag.to_le_bytes());
            extra.extend([2, 0, 1, 2]);
        }
        assert_eq!(strip_timestamp_extra_fields(&extra), [1, 0, 1, 0, 9]);
    }

    #[test]
    fn wrapped_manifest_with_bnd_build_time_and_build_dir_reports_text_diffs_and_targeted_remediation() {
        let man_a = wrap_manifest(&[
            "Manifest-Version: 1.0",
            "Bnd-LastModified: 1700000000001",
            "Build-Time: 2026-12-13T01:00:00Z",
            &format!("Build-Dir: {SHARED_ROOT}/checkout-a"),
        ]);
        let man_b = wrap_manifest(&[
            "Manifest-Version: 1.0",
            "Bnd-LastModified: 1700000000002",
            "Build-Time: 2026-12-13T02:00:00Z",
            &format!("Build-Dir: {SHARED_ROOT}/checkout-b"),
        ]);

        let spec = |data: &'static [u8]| ZipSpec {
            name: "META-INF/MANIFEST.MF",
            data,
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: true,
        };
        let a_bytes: &'static [u8] = Box::leak(man_a.into_bytes().into_boxed_slice());
        let b_bytes: &'static [u8] = Box::leak(man_b.into_bytes().into_boxed_slice());
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jar");
        let b = dir.path().join("b.jar");
        fs::write(&a, build_zip(&[spec(a_bytes)])).unwrap();
        fs::write(&b, build_zip(&[spec(b_bytes)])).unwrap();

        let r = diff_artifacts(&a, &b, 50).unwrap();
        assert_eq!(r.content_changed, 1);
        let entry = &r.entry_diffs[0];
        assert!(entry.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(entry.categories.contains(&DiffCategory::Timestamp));
        assert!(r.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(r.categories.contains(&DiffCategory::Timestamp));

        assert!(
            entry
                .text_diffs
                .iter()
                .any(|d| d == "Bnd-LastModified: 1700000000001 -> 1700000000002"),
            "{:?}",
            entry.text_diffs
        );
        assert!(
            entry
                .text_diffs
                .iter()
                .any(|d| d == "Build-Time: 2026-12-13T01:00:00Z -> 2026-12-13T02:00:00Z"),
            "{:?}",
            entry.text_diffs
        );
        assert!(
            entry.text_diffs.iter().any(|d| d
                == &format!(
                    "Build-Dir: {SHARED_ROOT}/checkout-a -> {SHARED_ROOT}/checkout-b"
                )),
            "{:?}",
            entry.text_diffs
        );
        assert!(entry.detail.contains("Bnd-LastModified:"));
        assert!(
            r.remediations
                .iter()
                .any(|m| m.contains("-noextraheaders: true") && m.contains("-reproducible: true")),
            "{:?}",
            r.remediations
        );
    }

    #[test]
    fn binary_classification_collects_both_path_and_host_and_only_in_entries_populate_categories() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jar");
        let b = dir.path().join("b.jar");

        let only_a_manifest = wrap_manifest(&[
            "Manifest-Version: 1.0",
            "Built-By: alice",
            &format!("Build-Dir: {SHARED_ROOT}/only-a"),
        ]);
        let only_a_bytes: &'static [u8] =
            Box::leak(only_a_manifest.into_bytes().into_boxed_slice());

        let specs_a = [
            ZipSpec {
                name: "META-INF/ONLY_A.MF",
                data: only_a_bytes,
                dos_time: 0x0800,
                dos_date: 0x5821,
                external_attr: 0o100644 << 16,
                deflate: true,
            },
            ZipSpec {
                name: "data/blob.bin",
                data: b"\xff\xfe/Users/alice/work\0Built-By: alice\0",
                dos_time: 0x0800,
                dos_date: 0x5821,
                external_attr: 0o100644 << 16,
                deflate: true,
            },
        ];
        let specs_b = [ZipSpec {
            name: "data/blob.bin",
            data: b"\xff\xfe/Users/bob/work\0Built-By: bob\0",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: true,
        }];
        fs::write(&a, build_zip(&specs_a)).unwrap();
        fs::write(&b, build_zip(&specs_b)).unwrap();

        let r = diff_artifacts(&a, &b, 50).unwrap();
        let only_a = r
            .entry_diffs
            .iter()
            .find(|d| d.path == "META-INF/ONLY_A.MF")
            .unwrap();
        assert_eq!(only_a.category, Some(DiffCategory::EmbeddedAbsolutePath));
        assert!(only_a.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(only_a.categories.contains(&DiffCategory::EmbeddedHostnameOrUser));

        let blob = r
            .entry_diffs
            .iter()
            .find(|d| d.path == "data/blob.bin")
            .unwrap();
        assert!(blob.text_diffs.is_empty());
        assert!(blob.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(blob.categories.contains(&DiffCategory::EmbeddedHostnameOrUser));
    }

    #[cfg(unix)]
    #[test]
    fn u_stat_04_diff_directories_includes_nested_symlinks_and_detects_root_paths() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let ws_a = dir.path().join("wsA");
        let ws_b = dir.path().join("wsB");
        let out_a = ws_a.join("build/out");
        let out_b = ws_b.join("build/out");
        fs::create_dir_all(out_a.join("sub")).unwrap();
        fs::create_dir_all(out_b.join("sub")).unwrap();
        fs::write(out_a.join("regular.txt"), b"same\n").unwrap();
        fs::write(out_b.join("regular.txt"), b"same\n").unwrap();

        // Identical broken relative symlink in both -> identical target, still tracked.
        symlink("../missing.dat", out_a.join("sub/same_broken")).unwrap();
        symlink("../missing.dat", out_b.join("sub/same_broken")).unwrap();

        // Broken relocated symlinks embedding different workspace paths -> NOT identical.
        symlink(ws_a.join("gen/a.txt"), out_a.join("sub/relocated_broken")).unwrap();
        symlink(ws_b.join("gen/a.txt"), out_b.join("sub/relocated_broken")).unwrap();

        // Symlink vs regular file with same name -> ContentDiff ("entry type differs").
        symlink("regular.txt", out_a.join("kind_mismatch")).unwrap();
        fs::write(out_b.join("kind_mismatch"), b"regular.txt").unwrap();

        // Only in A symlink embedding a user path.
        symlink("/Users/alice/only_a.bin", out_a.join("only_a_link")).unwrap();

        let report = diff_artifacts(&out_a, &out_b, 50).unwrap();
        assert_eq!(report.kind, ArtifactDiffKind::ContentDiff);
        assert!(!report.bytes_identical);
        assert!(report.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(report.entry_diffs.iter().any(|d| {
            d.path == "sub/relocated_broken"
                && d.kind == EntryDiffKind::ContentChanged
                && d.categories.contains(&DiffCategory::EmbeddedAbsolutePath)
                && d.detail.contains("symlink target differs")
        }));
        assert!(report.entry_diffs.iter().any(|d| {
            d.path == "kind_mismatch"
                && d.kind == EntryDiffKind::ContentChanged
                && d.detail.contains("entry type differs")
        }));
        assert!(report.entry_diffs.iter().any(|d| {
            d.path == "only_a_link"
                && d.kind == EntryDiffKind::OnlyInA
                && d.categories.contains(&DiffCategory::EmbeddedAbsolutePath)
        }));

        // find_root_occurrences inspects nested broken symlinks without failing on missing target.
        let hits = find_root_occurrences(&out_a, &ws_a.to_string_lossy()).unwrap();
        assert!(
            hits.iter()
                .any(|h| h.entry == "sub/relocated_broken" && h.line.contains("symlink ->")),
            "expected symlink occurrence for {}, got {hits:#?}",
            ws_a.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn v_stat_07_diff_regular_files_and_directories_detect_unix_executable_bit_mismatch() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let file_a = dir.path().join("tool_a.sh");
        let file_b = dir.path().join("tool_b.sh");
        let file_b_same_exec = dir.path().join("tool_b_exec.sh");
        fs::write(&file_a, b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(&file_b, b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(&file_b_same_exec, b"#!/bin/sh\necho hi\n").unwrap();

        fs::set_permissions(&file_a, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&file_b, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&file_b_same_exec, fs::Permissions::from_mode(0o755)).unwrap();

        let rf = diff_artifacts(&file_a, &file_b, 50).unwrap();
        assert!(!rf.bytes_identical);
        assert_eq!(rf.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rf.metadata_changed, 1);
        assert_eq!(rf.content_changed, 0);
        assert!(rf.categories.contains(&DiffCategory::Permissions));
        assert!(rf
            .entry_diffs
            .iter()
            .any(|d| d.kind == EntryDiffKind::MetadataChanged
                && d.detail.contains("executable permissions differ")));

        let rf_same = diff_artifacts(&file_b, &file_b_same_exec, 50).unwrap();
        assert!(rf_same.bytes_identical);
        assert_eq!(rf_same.kind, ArtifactDiffKind::Identical);

        // Non-executable umask differences (0644 vs 0640) do not differ in 0o111 exec mask.
        let file_umask = dir.path().join("tool_umask.sh");
        fs::write(&file_umask, b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&file_umask, fs::Permissions::from_mode(0o640)).unwrap();
        let rf_umask = diff_artifacts(&file_a, &file_umask, 50).unwrap();
        assert!(rf_umask.bytes_identical);
        assert_eq!(rf_umask.kind, ArtifactDiffKind::Identical);

        // Same check across directories.
        let dir_a = dir.path().join("dir_a");
        let dir_b = dir.path().join("dir_b");
        fs::create_dir_all(dir_a.join("bin")).unwrap();
        fs::create_dir_all(dir_b.join("bin")).unwrap();
        fs::write(dir_a.join("bin/run"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::write(dir_b.join("bin/run"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(dir_a.join("bin/run"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(dir_b.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();

        let rd = diff_artifacts(&dir_a, &dir_b, 50).unwrap();
        assert!(!rd.bytes_identical);
        assert_eq!(rd.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rd.metadata_changed, 1);
        assert_eq!(rd.content_changed, 0);
        assert_ne!(rd.sha256_a, rd.sha256_b);
        assert!(rd.categories.contains(&DiffCategory::Permissions));
        assert!(rd.entry_diffs.iter().any(|d| {
            d.path == "bin/run"
                && d.kind == EntryDiffKind::MetadataChanged
                && d.detail.contains("executable permissions differ")
        }));
    }

    #[test]
    fn w_stat_03_archive_timestamp_diffs_do_not_hide_prefix_comment_or_padding_changes() {
        fn build_prefixed_zip(prefix: &[u8], specs: &[ZipSpec<'_>], comment: &[u8]) -> Vec<u8> {
            let mut out = prefix.to_vec();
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

                out.extend_from_slice(&LFH_SIG.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&method.to_le_bytes());
                out.extend_from_slice(&spec.dos_time.to_le_bytes());
                out.extend_from_slice(&spec.dos_date.to_le_bytes());
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                out.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(name_bytes);
                out.extend_from_slice(&payload);

                cd.extend_from_slice(&CD_SIG.to_le_bytes());
                cd.extend_from_slice(&0x031Eu16.to_le_bytes());
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&method.to_le_bytes());
                cd.extend_from_slice(&spec.dos_time.to_le_bytes());
                cd.extend_from_slice(&spec.dos_date.to_le_bytes());
                cd.extend_from_slice(&crc.to_le_bytes());
                cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                cd.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
                cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&spec.external_attr.to_le_bytes());
                cd.extend_from_slice(&lfh_offset.to_le_bytes());
                cd.extend_from_slice(name_bytes);
            }
            let cd_offset = out.len() as u32;
            let cd_size = cd.len() as u32;
            out.extend_from_slice(&cd);

            out.extend_from_slice(&EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
            out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
            out.extend_from_slice(comment);
            out
        }

        let dir = tempdir().unwrap();
        let entry_t1 = ZipSpec {
            name: "app/Main.class",
            data: b"\xCA\xFE\xBA\xBEhello",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: true,
        };
        let entry_t2 = ZipSpec {
            dos_time: 0x1000,
            ..entry_t1
        };

        // 1. Launcher script prefix change combined with entry timestamp diff MUST be ContentDiff,
        //    never hidden behind TimestampOnly!
        let jar_a = dir.path().join("exec-a.jar");
        let jar_b = dir.path().join("exec-b.jar");
        fs::write(
            &jar_a,
            build_prefixed_zip(b"#!/bin/sh\nAPP_ENV=prod\nexec java -jar \"$0\"\n", &[entry_t1], b""),
        )
        .unwrap();
        fs::write(
            &jar_b,
            build_prefixed_zip(b"#!/bin/sh\nAPP_ENV=dev\nexec java -jar \"$0\"\n", &[entry_t2], b""),
        )
        .unwrap();
        let rep_prefix = diff_artifacts(&jar_a, &jar_b, 50).unwrap();
        assert!(!rep_prefix.bytes_identical);
        assert_eq!(rep_prefix.kind, ArtifactDiffKind::ContentDiff);
        assert_eq!(rep_prefix.content_changed, 1);
        assert_eq!(rep_prefix.timestamp_changed, 1);
        assert!(rep_prefix
            .entry_diffs
            .iter()
            .any(|d| d.path == "(archive)" && d.kind == EntryDiffKind::ContentChanged && d.detail.contains("bytes before the first entry differ")));

        // 2. Archive comment change combined with entry timestamp diff MUST NOT be TimestampOnly.
        let jar_c1 = dir.path().join("comment-a.jar");
        let jar_c2 = dir.path().join("comment-b.jar");
        fs::write(&jar_c1, build_prefixed_zip(b"", &[entry_t1], b"built-1")).unwrap();
        fs::write(&jar_c2, build_prefixed_zip(b"", &[entry_t2], b"built-2")).unwrap();
        let rep_comment = diff_artifacts(&jar_c1, &jar_c2, 50).unwrap();
        assert_eq!(rep_comment.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rep_comment.metadata_changed, 1);
        assert_eq!(rep_comment.timestamp_changed, 1);
        assert!(rep_comment
            .entry_diffs
            .iter()
            .any(|d| d.detail.contains("archive comment differs")));

        // 3. Unreferenced padding bytes between entry and CD combined with entry timestamp diff
        //    MUST NOT be TimestampOnly.
        let jar_p1 = dir.path().join("pad-a.jar");
        let jar_p2 = dir.path().join("pad-b.jar");
        let plain_t1 = build_zip(&[entry_t1]);
        let mut padded_t2 = build_zip(&[entry_t2]);
        // Insert 8 padding bytes right before the Central Directory and update EOCD cd_offset.
        let eocd = find_eocd_offset(&padded_t2).unwrap();
        let cd_off = read_u32_le(&padded_t2, eocd + 16).unwrap() as usize;
        let pad = b"PADDING!";
        padded_t2.splice(cd_off..cd_off, pad.iter().copied());
        let new_eocd = eocd + pad.len();
        let new_cd_off = (cd_off + pad.len()) as u32;
        padded_t2[new_eocd + 16..new_eocd + 20].copy_from_slice(&new_cd_off.to_le_bytes());
        fs::write(&jar_p1, &plain_t1).unwrap();
        fs::write(&jar_p2, &padded_t2).unwrap();
        let rep_pad = diff_artifacts(&jar_p1, &jar_p2, 50).unwrap();
        assert_eq!(rep_pad.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rep_pad.metadata_changed, 1);
        assert_eq!(rep_pad.timestamp_changed, 1);
        assert!(rep_pad
            .entry_diffs
            .iter()
            .any(|d| d.detail.contains("unreferenced container padding bytes differ")));
    }

    #[cfg(unix)]
    #[test]
    fn w_stat_04_archive_unix_executable_bit_mismatch_is_detected() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let jar_bytes = build_zip(&[single_entry_spec(true)]);
        let jar_exec = dir.path().join("exec.jar");
        let jar_non_exec = dir.path().join("nonexec.jar");
        let jar_exec_copy = dir.path().join("exec-copy.jar");
        fs::write(&jar_exec, &jar_bytes).unwrap();
        fs::write(&jar_non_exec, &jar_bytes).unwrap();
        fs::write(&jar_exec_copy, &jar_bytes).unwrap();
        fs::set_permissions(&jar_exec, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&jar_non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&jar_exec_copy, fs::Permissions::from_mode(0o755)).unwrap();

        let rep = diff_artifacts(&jar_exec, &jar_non_exec, 50).unwrap();
        assert!(!rep.bytes_identical);
        assert_eq!(rep.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rep.metadata_changed, 1);
        assert_eq!(rep.content_changed, 0);
        assert!(rep.categories.contains(&DiffCategory::Permissions));
        assert!(rep.entry_diffs.iter().any(|d| {
            d.kind == EntryDiffKind::MetadataChanged
                && d.detail.contains("executable permissions differ")
        }));

        let rep_same = diff_artifacts(&jar_exec, &jar_exec_copy, 50).unwrap();
        assert!(rep_same.bytes_identical);
        assert_eq!(rep_same.kind, ArtifactDiffKind::Identical);

        // Also check when nested in directories (no duplicate permissions entries).
        let dir_a = dir.path().join("da");
        let dir_b = dir.path().join("db");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let ts_bytes = build_zip(&[ZipSpec {
            dos_time: 0x1000,
            ..single_entry_spec(true)
        }]);
        fs::write(dir_a.join("app.jar"), &jar_bytes).unwrap();
        fs::write(dir_b.join("app.jar"), &ts_bytes).unwrap();
        fs::set_permissions(dir_a.join("app.jar"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(dir_b.join("app.jar"), fs::Permissions::from_mode(0o644)).unwrap();
        let rep_dir = diff_artifacts(&dir_a, &dir_b, 50).unwrap();
        assert!(!rep_dir.bytes_identical);
        assert_eq!(rep_dir.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rep_dir.metadata_changed, 1);
        assert_eq!(rep_dir.timestamp_changed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn x_stat_04_directory_comparison_preserves_backslashes_and_trailing_spaces_on_unix() {
        let dir = tempdir().unwrap();

        // 1. `a\b` (single file with literal backslash) vs `a/b` (nested file) with identical bytes
        //    must NOT collapse to Identical.
        let da = dir.path().join("da");
        let db = dir.path().join("db");
        fs::create_dir_all(&da).unwrap();
        fs::create_dir_all(db.join("a")).unwrap();
        fs::write(da.join("a\\b"), b"same\n").unwrap();
        fs::write(db.join("a/b"), b"same\n").unwrap();

        let rep_bs = diff_artifacts(&da, &db, 50).unwrap();
        assert!(!rep_bs.bytes_identical);
        assert_eq!(rep_bs.kind, ArtifactDiffKind::ContentDiff);
        assert_eq!(rep_bs.only_in_a, 1);
        assert_eq!(rep_bs.only_in_b, 1);
        assert_ne!(rep_bs.sha256_a, rep_bs.sha256_b);
        assert!(rep_bs
            .entry_diffs
            .iter()
            .any(|d| d.path == "a\\b" && d.kind == EntryDiffKind::OnlyInA));
        assert!(rep_bs
            .entry_diffs
            .iter()
            .any(|d| d.path == "a/b" && d.kind == EntryDiffKind::OnlyInB));

        // 2. Same directory containing BOTH `a\b` and `a/b`: neither entry overwrites the other.
        let dc = dir.path().join("dc");
        let dd = dir.path().join("dd");
        fs::create_dir_all(dc.join("a")).unwrap();
        fs::create_dir_all(dd.join("a")).unwrap();
        fs::write(dc.join("a\\b"), b"left\n").unwrap();
        fs::write(dc.join("a/b"), b"nested\n").unwrap();
        fs::write(dd.join("a\\b"), b"right\n").unwrap();
        fs::write(dd.join("a/b"), b"nested\n").unwrap();

        let rep_both = diff_artifacts(&dc, &dd, 50).unwrap();
        assert!(!rep_both.bytes_identical);
        assert_eq!(rep_both.entries_a, 2);
        assert_eq!(rep_both.entries_b, 2);
        assert_eq!(rep_both.content_changed, 1);
        assert!(rep_both
            .entry_diffs
            .iter()
            .any(|d| d.path == "a\\b" && d.kind == EntryDiffKind::ContentChanged));

        // 3. `result` vs `result ` remain distinct.
        let de = dir.path().join("de");
        let df = dir.path().join("df");
        fs::create_dir_all(&de).unwrap();
        fs::create_dir_all(&df).unwrap();
        fs::write(de.join("result"), b"same\n").unwrap();
        fs::write(df.join("result "), b"same\n").unwrap();

        let rep_ws = diff_artifacts(&de, &df, 50).unwrap();
        assert!(!rep_ws.bytes_identical);
        assert_eq!(rep_ws.kind, ArtifactDiffKind::ContentDiff);
        assert_eq!(rep_ws.only_in_a, 1);
        assert_eq!(rep_ws.only_in_b, 1);
    }

    #[test]
    fn y_stat_02_physical_local_header_reordering_with_matching_cd_and_timestamp_diff_is_not_timestamp_only() {
        /// Build a stored ZIP where `lfh_specs` defines physical local-header order in the file
        /// body while `cd_order` lists indices into `lfh_specs` for the Central Directory order.
        fn build_zip_with_distinct_lfh_and_cd_order(
            lfh_specs: &[ZipSpec<'_>],
            cd_order: &[usize],
        ) -> Vec<u8> {
            let mut out = Vec::new();
            let mut lfh_offsets = vec![0u32; lfh_specs.len()];
            for (idx, spec) in lfh_specs.iter().enumerate() {
                lfh_offsets[idx] = out.len() as u32;
                let crc = crc32_ieee(spec.data);
                let name_bytes = spec.name.as_bytes();
                let len = spec.data.len() as u32;
                out.extend_from_slice(&LFH_SIG.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&spec.dos_time.to_le_bytes());
                out.extend_from_slice(&spec.dos_date.to_le_bytes());
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(name_bytes);
                out.extend_from_slice(spec.data);
            }

            let cd_offset = out.len() as u32;
            let mut cd = Vec::new();
            for &idx in cd_order {
                let spec = &lfh_specs[idx];
                let crc = crc32_ieee(spec.data);
                let name_bytes = spec.name.as_bytes();
                let len = spec.data.len() as u32;
                cd.extend_from_slice(&CD_SIG.to_le_bytes());
                cd.extend_from_slice(&0x031Eu16.to_le_bytes());
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&spec.dos_time.to_le_bytes());
                cd.extend_from_slice(&spec.dos_date.to_le_bytes());
                cd.extend_from_slice(&crc.to_le_bytes());
                cd.extend_from_slice(&len.to_le_bytes());
                cd.extend_from_slice(&len.to_le_bytes());
                cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&spec.external_attr.to_le_bytes());
                cd.extend_from_slice(&lfh_offsets[idx].to_le_bytes());
                cd.extend_from_slice(name_bytes);
            }
            let cd_size = cd.len() as u32;
            out.extend_from_slice(&cd);

            out.extend_from_slice(&EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&(cd_order.len() as u16).to_le_bytes());
            out.extend_from_slice(&(cd_order.len() as u16).to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }

        let dir = tempdir().unwrap();
        let manifest_a = ZipSpec {
            name: "META-INF/MANIFEST.MF",
            data: b"Manifest-Version: 1.0\r\nMain-Class: app.Main\r\n",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: false,
        };
        let class_a = ZipSpec {
            name: "app/Main.class",
            data: b"\xCA\xFE\xBA\xBEmain",
            dos_time: 0x0800,
            dos_date: 0x5821,
            external_attr: 0o100644 << 16,
            deflate: false,
        };

        // Both archives have identical Central Directory order: [app/Main.class, META-INF/MANIFEST.MF].
        // Archive A places MANIFEST.MF first physically (valid for JarInputStream.getManifest()).
        // Archive B places app/Main.class first physically AND changes timestamps.
        let jar_a = dir.path().join("a.jar");
        let jar_b_ts = dir.path().join("b-ts.jar");
        let jar_b_same_ts = dir.path().join("b-same-ts.jar");
        fs::write(
            &jar_a,
            build_zip_with_distinct_lfh_and_cd_order(&[manifest_a, class_a], &[1, 0]),
        )
        .unwrap();
        let manifest_b = ZipSpec {
            dos_time: 0x1000,
            ..manifest_a
        };
        let class_b = ZipSpec {
            dos_time: 0x1000,
            ..class_a
        };
        fs::write(
            &jar_b_ts,
            build_zip_with_distinct_lfh_and_cd_order(&[class_b, manifest_b], &[0, 1]),
        )
        .unwrap();
        fs::write(
            &jar_b_same_ts,
            build_zip_with_distinct_lfh_and_cd_order(&[class_a, manifest_a], &[0, 1]),
        )
        .unwrap();

        let rep_ts = diff_artifacts(&jar_a, &jar_b_ts, 50).unwrap();
        assert_ne!(
            rep_ts.kind,
            ArtifactDiffKind::TimestampOnly,
            "physical LFH reordering must never be masked as TimestampOnly: {rep_ts:?}"
        );
        assert_eq!(rep_ts.kind, ArtifactDiffKind::MetadataOnly);
        assert_eq!(rep_ts.order_changed, 2);
        assert_eq!(rep_ts.timestamp_changed, 2);
        assert!(rep_ts.categories.contains(&DiffCategory::EntryOrder));
        assert!(rep_ts
            .entry_diffs
            .iter()
            .any(|d| d.path == "META-INF/MANIFEST.MF"
                && d.kind == EntryDiffKind::OrderChanged
                && d.detail.contains("physical local-header entry order")));

        let rep_same_ts = diff_artifacts(&jar_a, &jar_b_same_ts, 50).unwrap();
        assert_eq!(rep_same_ts.kind, ArtifactDiffKind::OrderOnly);
        assert_eq!(rep_same_ts.order_changed, 2);
        assert!(rep_same_ts.categories.contains(&DiffCategory::EntryOrder));
    }
}
