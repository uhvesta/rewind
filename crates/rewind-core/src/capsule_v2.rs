use crate::prng::SplitMix64;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const CAPSULE_V2_MAGIC: &[u8; 8] = b"RWCAP002";
pub const CAPSULE_V2_VERSION: u32 = 2;
pub const CAPSULE_V2_SCHEMA_VERSION: &str = "rewind-capsule/v2";
pub const SLAB_TAG_SITE_TABLE: u8 = 6;

const SLAB_COUNT: u32 = 5;
const MAX_SLAB_COUNT: u32 = 6;
const HEADER_LEN: usize = 16;
const FOOTER_LEN: usize = 32;
const STAGE3_RNG_SALT: u64 = 0xA1B2_C3D4;

// ---------------------------------------------------------------------------
// Slab 1: SyncRing
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SyncOpKind {
    #[default]
    Lock = 1,
    Unlock = 2,
    Park = 3,
    Unpark = 4,
    VolatileRead = 5,
    VolatileWrite = 6,
    AtomicRmw = 7,
    TaskSubmit = 8,
    TaskRun = 9,
    Await = 10,
}

impl SyncOpKind {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Lock),
            2 => Some(Self::Unlock),
            3 => Some(Self::Park),
            4 => Some(Self::Unpark),
            5 => Some(Self::VolatileRead),
            6 => Some(Self::VolatileWrite),
            7 => Some(Self::AtomicRmw),
            8 => Some(Self::TaskSubmit),
            9 => Some(Self::TaskRun),
            10 => Some(Self::Await),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRingEntry {
    pub thread_id: u64,
    pub lamport_clock: u64,
    pub op_kind: SyncOpKind,
    pub resource_id: u64,
    pub site_id: u32,
}

// ---------------------------------------------------------------------------
// Slab 2: EntropyHeader + ClockRngEntry
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ClockRngKind {
    #[default]
    SystemClock = 1,
    NanoTime = 2,
    UnseededRng = 3,
    SecureRandom = 4,
    Uuid = 5,
    HashSalt = 6,
}

impl ClockRngKind {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::SystemClock),
            2 => Some(Self::NanoTime),
            3 => Some(Self::UnseededRng),
            4 => Some(Self::SecureRandom),
            5 => Some(Self::Uuid),
            6 => Some(Self::HashSalt),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntropyHeader {
    pub master_entropy_seed: u64,
    pub salt32l: Option<i64>,
    pub python_hash_seed: Option<u32>,
    pub virtual_clock_epoch_ns: i64,
    pub timezone: String,
    pub locale: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClockRngEntry {
    pub seq: u64,
    pub thread_id: u64,
    pub kind: ClockRngKind,
    pub site_id: u32,
    pub value_u64: u64,
    pub value_i64: i64,
}

// ---------------------------------------------------------------------------
// Slab 3: WireFrame
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    #[default]
    Tcp = 1,
    Http = 2,
    Grpc = 3,
    Jdbc = 4,
    DbApi2 = 5,
}

impl WireProtocol {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Tcp),
            2 => Some(Self::Http),
            3 => Some(Self::Grpc),
            4 => Some(Self::Jdbc),
            5 => Some(Self::DbApi2),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WireDirection {
    #[default]
    Inbound = 1,
    Outbound = 2,
}

impl WireDirection {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Inbound),
            2 => Some(Self::Outbound),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireFrame {
    pub conn_id: u64,
    pub protocol: WireProtocol,
    pub direction: WireDirection,
    pub seq: u64,
    pub payload_bytes: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Slab 4: EnvFileTable
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvFileTable {
    pub env_vars: BTreeMap<String, String>,
    pub sys_props: BTreeMap<String, String>,
    pub workspace_files_read: Vec<String>,
    pub worker_prefix_tests: Vec<String>,
}

impl EnvFileTable {
    /// Sort and deduplicate `workspace_files_read` without altering `worker_prefix_tests` order.
    pub fn deduplicate_files(&mut self) {
        self.workspace_files_read.sort();
        self.workspace_files_read.dedup();
    }
}

// ---------------------------------------------------------------------------
// Slab 5: FailureAnchor
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampledThread {
    pub thread_id: u64,
    pub name: String,
    pub state: String,
    pub stack_frames: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureAnchor {
    pub target_id: String,
    pub exception_class: String,
    pub message: String,
    pub stack_frames: Vec<String>,
    pub frozen_before_teardown: bool,
    pub sampled_threads: Vec<SampledThread>,
}

// ---------------------------------------------------------------------------
// Top-Level CapsuleV2 + Deterministic Binary Codec
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleV2 {
    pub sync_ring: Vec<SyncRingEntry>,
    pub entropy_header: EntropyHeader,
    pub clock_rng_entries: Vec<ClockRngEntry>,
    pub wire_frames: Vec<WireFrame>,
    pub env_file_table: EnvFileTable,
    pub failure_anchor: FailureAnchor,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub site_table: BTreeMap<u32, String>,
}

impl CapsuleV2 {
    pub fn resolve_site(&self, site_id: u32) -> Option<&str> {
        self.site_table.get(&site_id).map(String::as_str)
    }

    pub fn encode_binary(&self) -> Vec<u8> {
        let slab_count: u32 = if self.site_table.is_empty() {
            SLAB_COUNT
        } else {
            MAX_SLAB_COUNT
        };
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(CAPSULE_V2_MAGIC);
        out.extend_from_slice(&CAPSULE_V2_VERSION.to_le_bytes());
        out.extend_from_slice(&slab_count.to_le_bytes());

        // Slab 1: SyncRing
        let mut s1 = Vec::with_capacity(4 + self.sync_ring.len() * 29);
        write_u32(&mut s1, self.sync_ring.len());
        for entry in &self.sync_ring {
            s1.extend_from_slice(&entry.thread_id.to_le_bytes());
            s1.extend_from_slice(&entry.lamport_clock.to_le_bytes());
            s1.push(entry.op_kind.as_u8());
            s1.extend_from_slice(&entry.resource_id.to_le_bytes());
            s1.extend_from_slice(&entry.site_id.to_le_bytes());
        }
        write_slab(&mut out, 1, &s1);

        // Slab 2: EntropyHeader + ClockRngEntry
        let mut s2 = Vec::with_capacity(64 + self.clock_rng_entries.len() * 37);
        s2.extend_from_slice(&self.entropy_header.master_entropy_seed.to_le_bytes());
        match self.entropy_header.salt32l {
            Some(v) => {
                s2.push(1);
                s2.extend_from_slice(&v.to_le_bytes());
            }
            None => s2.push(0),
        }
        match self.entropy_header.python_hash_seed {
            Some(v) => {
                s2.push(1);
                s2.extend_from_slice(&v.to_le_bytes());
            }
            None => s2.push(0),
        }
        s2.extend_from_slice(&self.entropy_header.virtual_clock_epoch_ns.to_le_bytes());
        write_str(&mut s2, &self.entropy_header.timezone);
        write_str(&mut s2, &self.entropy_header.locale);
        write_u32(&mut s2, self.clock_rng_entries.len());
        for entry in &self.clock_rng_entries {
            s2.extend_from_slice(&entry.seq.to_le_bytes());
            s2.extend_from_slice(&entry.thread_id.to_le_bytes());
            s2.push(entry.kind.as_u8());
            s2.extend_from_slice(&entry.site_id.to_le_bytes());
            s2.extend_from_slice(&entry.value_u64.to_le_bytes());
            s2.extend_from_slice(&entry.value_i64.to_le_bytes());
        }
        write_slab(&mut out, 2, &s2);

        // Slab 3: WireFrame
        let mut s3 = Vec::with_capacity(4 + self.wire_frames.len() * 32);
        write_u32(&mut s3, self.wire_frames.len());
        for frame in &self.wire_frames {
            s3.extend_from_slice(&frame.conn_id.to_le_bytes());
            s3.push(frame.protocol.as_u8());
            s3.push(frame.direction.as_u8());
            s3.extend_from_slice(&frame.seq.to_le_bytes());
            write_bytes(&mut s3, &frame.payload_bytes);
        }
        write_slab(&mut out, 3, &s3);

        // Slab 4: EnvFileTable
        let mut s4 = Vec::with_capacity(128);
        write_btree_map(&mut s4, &self.env_file_table.env_vars);
        write_btree_map(&mut s4, &self.env_file_table.sys_props);
        write_str_slice(&mut s4, &self.env_file_table.workspace_files_read);
        write_str_slice(&mut s4, &self.env_file_table.worker_prefix_tests);
        write_slab(&mut out, 4, &s4);

        // Slab 5: FailureAnchor
        let mut s5 = Vec::with_capacity(128);
        write_str(&mut s5, &self.failure_anchor.target_id);
        write_str(&mut s5, &self.failure_anchor.exception_class);
        write_str(&mut s5, &self.failure_anchor.message);
        write_str_slice(&mut s5, &self.failure_anchor.stack_frames);
        s5.push(u8::from(self.failure_anchor.frozen_before_teardown));
        write_u32(&mut s5, self.failure_anchor.sampled_threads.len());
        for thread in &self.failure_anchor.sampled_threads {
            s5.extend_from_slice(&thread.thread_id.to_le_bytes());
            write_str(&mut s5, &thread.name);
            write_str(&mut s5, &thread.state);
            write_str_slice(&mut s5, &thread.stack_frames);
        }
        write_slab(&mut out, 5, &s5);

        // Slab 6 (optional): SiteTable
        if !self.site_table.is_empty() {
            let mut s6 = Vec::with_capacity(4 + self.site_table.len() * 24);
            write_u32(&mut s6, self.site_table.len());
            for (&site_id, symbol) in &self.site_table {
                s6.extend_from_slice(&site_id.to_le_bytes());
                write_str(&mut s6, symbol);
            }
            write_slab(&mut out, SLAB_TAG_SITE_TABLE, &s6);
        }

        let digest: [u8; 32] = Sha256::digest(&out).into();
        out.extend_from_slice(&digest);
        out
    }

    pub fn decode_binary(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN + FOOTER_LEN {
            bail!(
                "capsule-v2 buffer too short: {} bytes (minimum {})",
                bytes.len(),
                HEADER_LEN + FOOTER_LEN
            );
        }
        if &bytes[0..8] != CAPSULE_V2_MAGIC {
            bail!("invalid capsule-v2 magic header");
        }
        let version = u32::from_le_bytes(
            bytes[8..12]
                .try_into()
                .expect("slice length is 4 bytes"),
        );
        if version != CAPSULE_V2_VERSION {
            bail!(
                "unsupported capsule-v2 version: {version} (expected {CAPSULE_V2_VERSION})"
            );
        }
        let slab_count = u32::from_le_bytes(
            bytes[12..16]
                .try_into()
                .expect("slice length is 4 bytes"),
        );
        if slab_count != SLAB_COUNT && slab_count != MAX_SLAB_COUNT {
            bail!(
                "invalid capsule-v2 slab count: {slab_count} (expected {SLAB_COUNT} or {MAX_SLAB_COUNT})"
            );
        }

        let body_len = bytes.len() - FOOTER_LEN;
        let body = &bytes[..body_len];
        let footer = &bytes[body_len..];
        let computed_digest: [u8; 32] = Sha256::digest(body).into();
        if computed_digest.as_slice() != footer {
            bail!("capsule-v2 SHA-256 footer mismatch");
        }

        let mut reader = BinaryReader::new(&body[HEADER_LEN..]);
        let mut seen = [false; MAX_SLAB_COUNT as usize];

        let mut sync_ring = None;
        let mut entropy_and_clocks = None;
        let mut wire_frames = None;
        let mut env_file_table = None;
        let mut failure_anchor = None;
        let mut site_table: Option<BTreeMap<u32, String>> = None;

        for _ in 0..slab_count {
            let tag = reader.read_u8()?;
            let payload_len = reader.read_u32()? as usize;
            let payload = reader.read_bytes(payload_len)?;

            let idx = match tag {
                1..=6 => (tag - 1) as usize,
                other => bail!("unknown capsule-v2 slab tag: {other}"),
            };
            if seen[idx] {
                bail!("duplicate capsule-v2 slab tag: {tag}");
            }
            seen[idx] = true;

            let mut sr = BinaryReader::new(payload);
            match tag {
                1 => sync_ring = Some(decode_slab1(&mut sr)?),
                2 => entropy_and_clocks = Some(decode_slab2(&mut sr)?),
                3 => wire_frames = Some(decode_slab3(&mut sr)?),
                4 => env_file_table = Some(decode_slab4(&mut sr)?),
                5 => failure_anchor = Some(decode_slab5(&mut sr)?),
                SLAB_TAG_SITE_TABLE => site_table = Some(decode_slab6(&mut sr)?),
                _ => unreachable!(),
            }
            sr.finish().with_context(|| format!("slab {tag}"))?;
        }
        reader.finish().context("capsule-v2 body")?;

        let (entropy_header, clock_rng_entries) =
            entropy_and_clocks.context("missing slab 2")?;

        Ok(Self {
            sync_ring: sync_ring.context("missing slab 1")?,
            entropy_header,
            clock_rng_entries,
            wire_frames: wire_frames.context("missing slab 3")?,
            env_file_table: env_file_table.context("missing slab 4")?,
            failure_anchor: failure_anchor.context("missing slab 5")?,
            site_table: site_table.unwrap_or_default(),
        })
    }

    pub fn write_binary_file(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create capsule-v2 parent directory {}", parent.display())
                })?;
            }
        }
        let encoded = self.encode_binary();
        std::fs::write(path, encoded)
            .with_context(|| format!("failed to write capsule-v2 file {}", path.display()))
    }

    pub fn read_binary_file(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read capsule-v2 file {}", path.display()))?;
        Self::decode_binary(&bytes)
    }

    pub fn content_sha256(&self) -> String {
        let encoded = self.encode_binary();
        hex::encode(&encoded[encoded.len() - FOOTER_LEN..])
    }

    pub fn failure_signature(&self) -> String {
        let top_frame = self
            .failure_anchor
            .stack_frames
            .first()
            .map(String::as_str)
            .unwrap_or("");
        format!(
            "{}:{}:{}",
            self.failure_anchor.exception_class.trim(),
            self.failure_anchor.message.trim(),
            top_frame.trim()
        )
    }
}

fn write_u32(buf: &mut Vec<u8>, len: usize) {
    let len_u32 = u32::try_from(len).expect("capsule-v2 length exceeds u32::MAX");
    buf.extend_from_slice(&len_u32.to_le_bytes());
}

fn write_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    write_u32(buf, bytes.len());
    buf.extend_from_slice(bytes);
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    write_bytes(buf, s.as_bytes());
}

fn write_str_slice(buf: &mut Vec<u8>, items: &[String]) {
    write_u32(buf, items.len());
    for item in items {
        write_str(buf, item);
    }
}

fn write_btree_map(buf: &mut Vec<u8>, map: &BTreeMap<String, String>) {
    write_u32(buf, map.len());
    for (k, v) in map {
        write_str(buf, k);
        write_str(buf, v);
    }
}

fn write_slab(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    out.push(tag);
    write_u32(out, payload.len());
    out.extend_from_slice(payload);
}

struct BinaryReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinaryReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn check_count(&self, count: usize, min_elem_bytes: usize, label: &str) -> Result<()> {
        let min_bytes = count
            .checked_mul(min_elem_bytes)
            .with_context(|| format!("{label} count overflow: {count}"))?;
        if min_bytes > self.remaining() {
            bail!(
                "{label} count {count} exceeds remaining bytes ({})",
                self.remaining()
            );
        }
        Ok(())
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.remaining() {
            bail!(
                "unexpected EOF: needed {len} bytes, remaining {}",
                self.remaining()
            );
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_bool(&mut self) -> Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => bail!("invalid bool byte: {other}"),
        }
    }

    fn read_u32(&mut self) -> Result<u32> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes(
            bytes.try_into().expect("slice length is 4 bytes"),
        ))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let bytes = self.read_bytes(8)?;
        Ok(u64::from_le_bytes(
            bytes.try_into().expect("slice length is 8 bytes"),
        ))
    }

    fn read_i64(&mut self) -> Result<i64> {
        let bytes = self.read_bytes(8)?;
        Ok(i64::from_le_bytes(
            bytes.try_into().expect("slice length is 8 bytes"),
        ))
    }

    fn read_len_bytes(&mut self) -> Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        Ok(self.read_bytes(len)?.to_vec())
    }

    fn read_string(&mut self) -> Result<String> {
        let len = self.read_u32()? as usize;
        let raw = self.read_bytes(len)?;
        let s = std::str::from_utf8(raw).context("invalid UTF-8 string in capsule-v2")?;
        Ok(s.to_owned())
    }

    fn read_string_vec(&mut self, label: &str) -> Result<Vec<String>> {
        let count = self.read_u32()? as usize;
        self.check_count(count, 4, label)?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.read_string()?);
        }
        Ok(out)
    }

    fn read_btree_map(&mut self, label: &str) -> Result<BTreeMap<String, String>> {
        let count = self.read_u32()? as usize;
        self.check_count(count, 8, label)?;
        let mut map = BTreeMap::new();
        for _ in 0..count {
            let k = self.read_string()?;
            let v = self.read_string()?;
            map.insert(k, v);
        }
        Ok(map)
    }

    fn finish(&self) -> Result<()> {
        if self.pos != self.buf.len() {
            bail!(
                "trailing {} unparsed bytes",
                self.buf.len().saturating_sub(self.pos)
            );
        }
        Ok(())
    }
}

fn decode_slab1(sr: &mut BinaryReader<'_>) -> Result<Vec<SyncRingEntry>> {
    let count = sr.read_u32()? as usize;
    sr.check_count(count, 29, "sync_ring")?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let thread_id = sr.read_u64()?;
        let lamport_clock = sr.read_u64()?;
        let op_byte = sr.read_u8()?;
        let op_kind = SyncOpKind::from_u8(op_byte)
            .with_context(|| format!("invalid SyncOpKind discriminant: {op_byte}"))?;
        let resource_id = sr.read_u64()?;
        let site_id = sr.read_u32()?;
        entries.push(SyncRingEntry {
            thread_id,
            lamport_clock,
            op_kind,
            resource_id,
            site_id,
        });
    }
    Ok(entries)
}

fn decode_slab2(sr: &mut BinaryReader<'_>) -> Result<(EntropyHeader, Vec<ClockRngEntry>)> {
    let master_entropy_seed = sr.read_u64()?;
    let salt32l = match sr.read_u8()? {
        0 => None,
        1 => Some(sr.read_i64()?),
        other => bail!("invalid optional tag for salt32l: {other}"),
    };
    let python_hash_seed = match sr.read_u8()? {
        0 => None,
        1 => Some(sr.read_u32()?),
        other => bail!("invalid optional tag for python_hash_seed: {other}"),
    };
    let virtual_clock_epoch_ns = sr.read_i64()?;
    let timezone = sr.read_string()?;
    let locale = sr.read_string()?;

    let entropy_header = EntropyHeader {
        master_entropy_seed,
        salt32l,
        python_hash_seed,
        virtual_clock_epoch_ns,
        timezone,
        locale,
    };

    let count = sr.read_u32()? as usize;
    sr.check_count(count, 37, "clock_rng_entries")?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let seq = sr.read_u64()?;
        let thread_id = sr.read_u64()?;
        let kind_byte = sr.read_u8()?;
        let kind = ClockRngKind::from_u8(kind_byte)
            .with_context(|| format!("invalid ClockRngKind discriminant: {kind_byte}"))?;
        let site_id = sr.read_u32()?;
        let value_u64 = sr.read_u64()?;
        let value_i64 = sr.read_i64()?;
        entries.push(ClockRngEntry {
            seq,
            thread_id,
            kind,
            site_id,
            value_u64,
            value_i64,
        });
    }
    Ok((entropy_header, entries))
}

fn decode_slab3(sr: &mut BinaryReader<'_>) -> Result<Vec<WireFrame>> {
    let count = sr.read_u32()? as usize;
    sr.check_count(count, 22, "wire_frames")?;
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let conn_id = sr.read_u64()?;
        let proto_byte = sr.read_u8()?;
        let protocol = WireProtocol::from_u8(proto_byte)
            .with_context(|| format!("invalid WireProtocol discriminant: {proto_byte}"))?;
        let dir_byte = sr.read_u8()?;
        let direction = WireDirection::from_u8(dir_byte)
            .with_context(|| format!("invalid WireDirection discriminant: {dir_byte}"))?;
        let seq = sr.read_u64()?;
        let payload_bytes = sr.read_len_bytes()?;
        frames.push(WireFrame {
            conn_id,
            protocol,
            direction,
            seq,
            payload_bytes,
        });
    }
    Ok(frames)
}

fn decode_slab4(sr: &mut BinaryReader<'_>) -> Result<EnvFileTable> {
    let env_vars = sr.read_btree_map("env_vars")?;
    let sys_props = sr.read_btree_map("sys_props")?;
    let workspace_files_read = sr.read_string_vec("workspace_files_read")?;
    let worker_prefix_tests = sr.read_string_vec("worker_prefix_tests")?;
    Ok(EnvFileTable {
        env_vars,
        sys_props,
        workspace_files_read,
        worker_prefix_tests,
    })
}

fn decode_slab5(sr: &mut BinaryReader<'_>) -> Result<FailureAnchor> {
    let target_id = sr.read_string()?;
    let exception_class = sr.read_string()?;
    let message = sr.read_string()?;
    let stack_frames = sr.read_string_vec("stack_frames")?;
    let frozen_before_teardown = sr.read_bool()?;
    let thread_count = sr.read_u32()? as usize;
    sr.check_count(thread_count, 20, "sampled_threads")?;
    let mut sampled_threads = Vec::with_capacity(thread_count);
    for _ in 0..thread_count {
        let thread_id = sr.read_u64()?;
        let name = sr.read_string()?;
        let state = sr.read_string()?;
        let thread_frames = sr.read_string_vec("sampled_thread.stack_frames")?;
        sampled_threads.push(SampledThread {
            thread_id,
            name,
            state,
            stack_frames: thread_frames,
        });
    }
    Ok(FailureAnchor {
        target_id,
        exception_class,
        message,
        stack_frames,
        frozen_before_teardown,
        sampled_threads,
    })
}

fn decode_slab6(sr: &mut BinaryReader<'_>) -> Result<BTreeMap<u32, String>> {
    let count = sr.read_u32()? as usize;
    sr.check_count(count, 8, "site_table")?;
    let mut out = BTreeMap::new();
    for _ in 0..count {
        let site_id = sr.read_u32()?;
        let symbol = sr.read_string()?;
        out.insert(site_id, symbol);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 7-Stage Multi-Axis Counterfactual Verdict State Machine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlakeAxis {
    TestOrderPollution,
    BrittleTest,
    CollectionHashOrder,
    UnseededRandomness,
    StatisticalHypothesis,
    TimeOrDeadlineMargin,
    ThreadOrAsyncScheduleRace,
    JmmMemoryVisibility,
    ExternalIoOrNetworkFault,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageRunRequest {
    pub stage: u8,
    pub target_id: String,
    pub worker_prefix_tests: Vec<String>,
    pub salt32l: Option<i64>,
    pub python_hash_seed: Option<u32>,
    pub rng_seed: u64,
    pub virtual_clock_epoch_ns: i64,
    pub timezone: String,
    pub queue_delay_ms: u64,
    pub schedule_seed: u64,
    pub stale_reads: bool,
    pub replay_wire_frames: bool,
    pub uninstrumented: bool,
}

/// Engagement receipt: the effective values the executor actually applied to
/// one execution, as measured inside the worker (not echoed from the request).
/// `None` means "not reported". The engine compares every reported value with
/// the request and requires the knob(s) a probe changed to be reported, so a
/// perturbation that silently did not take effect can never become a proof.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppliedKnobs {
    pub worker_prefix_tests: Option<Vec<String>>,
    pub salt32l: Option<i64>,
    pub python_hash_seed: Option<u32>,
    pub rng_seed: Option<u64>,
    pub virtual_clock_epoch_ns: Option<i64>,
    pub timezone: Option<String>,
    pub queue_delay_ms: Option<u64>,
    pub schedule_seed: Option<u64>,
    pub stale_reads: Option<bool>,
    pub replay_wire_frames: Option<bool>,
    pub uninstrumented: Option<bool>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageRunOutcome {
    pub passed: bool,
    pub failure_signature: Option<String>,
    pub event_hash: String,
    pub culprit_loc: Option<String>,
    /// Advisory executor hint only. The engine never names a polluter from
    /// it; polluters come from the engine's own confirmed bisection.
    pub polluter: Option<String>,
    pub missing_boundaries: Vec<String>,
    pub harness_error: Option<String>,
    /// What the executor actually applied (see [`AppliedKnobs`]).
    #[serde(default)]
    pub applied: Option<AppliedKnobs>,
}

pub trait StageExecutor {
    fn execute(&mut self, req: &StageRunRequest) -> Result<StageRunOutcome>;
}

/// Four-way classification of one probe execution relative to the
/// replay-stable baseline failure signature. Verdicts are built only from this.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum ProbeClass {
    /// Passed, inside the managed boundary, with an event hash and a receipt
    /// showing the requested perturbation took effect.
    VerifiedPass,
    /// Failed with exactly the baseline signature.
    MatchingFailure,
    /// Failed with another signature: neither flake proof nor ablation.
    DifferentFailure { signature: String },
    /// Harness error, missing boundaries, empty event hash, failure without a
    /// signature, or the perturbed axis was not engaged.
    Invalid { reason: String },
}

impl ProbeClass {
    fn describe(&self) -> String {
        match self {
            ProbeClass::VerifiedPass => "a verified pass".to_owned(),
            ProbeClass::MatchingFailure => "a matching failure".to_owned(),
            ProbeClass::DifferentFailure { signature } => {
                format!("a different failure (signature '{signature}')")
            }
            ProbeClass::Invalid { reason } => format!("invalid ({reason})"),
        }
    }
}

/// An axis that was not cleanly ablated (or not applicable), with the reason.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxisIssue {
    pub axis: FlakeAxis,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum FlakeVsConsistentVerdict {
    ProvenFlake {
        axis: FlakeAxis,
        evidence: String,
        pass_twin_hash: String,
        fail_twin_hash: String,
        threshold_ms: Option<u64>,
        polluter: Option<String>,
        culprit_loc: Option<String>,
    },
    ProvenConsistentBug {
        signature: String,
        /// Axes on which every probe was a matching failure.
        ablated_axes: Vec<FlakeAxis>,
        culprit_loc: Option<String>,
        /// Axes that did not apply to this capsule (never counted as ablated).
        #[serde(default)]
        skipped_axes: Vec<AxisIssue>,
    },
    Inconclusive {
        reason: String,
        missing_boundaries: Vec<String>,
        #[serde(default)]
        ablated_axes: Vec<FlakeAxis>,
        /// Axes with at least one invalid probe or an unconfirmed pass.
        #[serde(default)]
        invalid_axes: Vec<AxisIssue>,
        /// Axes whose probes failed with a signature other than the baseline's.
        #[serde(default)]
        different_failure_axes: Vec<AxisIssue>,
        #[serde(default)]
        skipped_axes: Vec<AxisIssue>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerdictEngineConfig {
    pub hash_rng_probes: usize,
    pub schedule_probes: usize,
    pub deadline_max_ms: u64,
    pub candidate_setters: Vec<String>,
}

impl Default for VerdictEngineConfig {
    fn default() -> Self {
        Self {
            hash_rng_probes: 6,
            schedule_probes: 8,
            deadline_max_ms: 2_000,
            candidate_setters: Vec::new(),
        }
    }
}

/// Seven-stage multi-axis counterfactual verdict engine for capsule v2.
///
/// # Status: not wired
///
/// No production [`StageExecutor`] exists: the only implementations are the
/// scripted test executors in this file (no Java or Python worker implements
/// it). `rewind repro` does not use this engine; it runs the 6-stage
/// capsule-v1 pipeline (`repro.rs`). No command calls [`Self::evaluate`].
///
/// # Evidence rules
///
/// Every execution is classified by [`classify_probe`] as a [`ProbeClass`]
/// relative to the baseline signature, and verdicts are built only from that:
///
/// - Stage 1 must fail with a reported, non-empty signature equal to the
///   capsule anchor (when the anchor is non-empty), inside the managed
///   boundary, and must replay twice with the same `event_hash`.
/// - `ProvenFlake` needs a `VerifiedPass` whose receipt shows exactly the
///   changed knob(s) applied, whose `event_hash` is non-empty and differs from
///   the fail twin's, confirmed by a second identical execution that is also a
///   `VerifiedPass` with the same `event_hash`. A failed confirmation marks
///   the axis invalid; it is never a proof.
/// - An axis is ablated only when every probe on it was a `MatchingFailure`.
///   Invalid probes put it in `invalid_axes`, other signatures in
///   `different_failure_axes`, inapplicable axes go to `skipped_axes`.
/// - The deadline threshold is reported only when bracketed by a matching
///   failure and a confirmed pass; any other midpoint aborts the bisection.
/// - `ProvenConsistentBug` needs no invalid and no different-failure axis and
///   a stage-7 uninstrumented matching failure reproduced twice identically.
///
/// # Execution budget
///
/// Deterministic (no hash-map iteration; perturbation values derive from a
/// SplitMix64 seeded by the capsule's master seed). With
/// `P = max(hash_rng_probes, 1)`, `S = schedule_probes`,
/// `K = candidate_setters.len()`, `n` = recorded prefix length,
/// `D = deadline_max_ms`, `W` = 1 if wire frames were recorded, the worst
/// case number of executions per verdict is
/// `2` (stage 1) `+ (n > 0 ? 4 + 2*ceil(log2 n) : 2K)` (stage 2) `+ 4P`
/// (stage 3) `+ 6 + 4 + (D > 0 ? 3 + ceil(log2 D) : 0)` (stage 4)
/// `+ 2S + 2` (stage 5) `+ 2W` (stage 6) `+ 2` (stage 7); 80 with the
/// defaults and a 3-test prefix.
#[derive(Clone, Debug, Default)]
pub struct CapsuleV2VerdictEngine {
    pub config: VerdictEngineConfig,
}

impl CapsuleV2VerdictEngine {
    pub fn new(config: VerdictEngineConfig) -> Self {
        Self { config }
    }

    pub fn evaluate<E: StageExecutor>(
        &self,
        capsule: &CapsuleV2,
        executor: &mut E,
    ) -> Result<FlakeVsConsistentVerdict> {
        let base = baseline_request(capsule);
        let mut book = AxisBook::default();

        // Stage 1: Exact Capsule Replay, twice. The baseline must fail with
        // the capsule's own failure and be replay-stable to anchor twins.
        let s1 = executor.execute(&base)?;
        if let Some(err) = &s1.harness_error {
            return Ok(book.inconclusive(
                format!("stage 1 exact capsule replay harness error: {err}"),
                s1.missing_boundaries,
            ));
        }
        if s1.passed {
            return Ok(book.inconclusive(
                "stage 1 exact capsule replay passed (failure not reproduced)".to_owned(),
                s1.missing_boundaries,
            ));
        }
        if !s1.missing_boundaries.is_empty() {
            return Ok(book.inconclusive(
                format!(
                    "stage 1 exact capsule replay reported missing boundaries {:?}: a replay that escaped the managed boundary cannot anchor twins",
                    s1.missing_boundaries
                ),
                s1.missing_boundaries,
            ));
        }
        if s1.event_hash.trim().is_empty() {
            return Ok(book.inconclusive(
                "stage 1 exact capsule replay reported an empty event_hash: it cannot anchor a fail twin".to_owned(),
                Vec::new(),
            ));
        }
        if let Err(reason) = engagement_check(&base, &base, s1.applied.as_ref()) {
            return Ok(book.inconclusive(
                format!("stage 1 exact capsule replay receipt mismatch: {reason}"),
                Vec::new(),
            ));
        }
        let Some(signature) = nonempty_signature(&s1).map(str::to_owned) else {
            return Ok(book.inconclusive(
                "stage 1 exact capsule replay failed without a failure signature; the capsule anchor is not substituted for an unreported signature".to_owned(),
                Vec::new(),
            ));
        };
        if let Some(anchor) = anchor_signature(capsule) {
            if signature != anchor {
                return Ok(book.inconclusive(
                    format!(
                        "stage 1 exact capsule replay failed with signature '{signature}' which differs from the capsule anchor '{anchor}'"
                    ),
                    Vec::new(),
                ));
            }
        }
        let s1b = executor.execute(&base)?;
        match classify_probe(&s1b, &base, &base, &signature, true) {
            ProbeClass::MatchingFailure if s1b.event_hash == s1.event_hash => {}
            ProbeClass::MatchingFailure => {
                return Ok(book.inconclusive(
                    format!(
                        "stage 1 baseline is not replay-stable: second exact replay event_hash '{}' differs from first '{}'",
                        s1b.event_hash, s1.event_hash
                    ),
                    Vec::new(),
                ));
            }
            other => {
                return Ok(book.inconclusive(
                    format!(
                        "stage 1 baseline is not replay-stable: second exact replay was {}",
                        other.describe()
                    ),
                    s1b.missing_boundaries,
                ));
            }
        }
        let baseline_culprit = s1.culprit_loc.clone();
        let mut ctx = ProbeCtx {
            executor,
            base: base.clone(),
            signature: signature.clone(),
            fail_twin_hash: s1.event_hash.clone(),
        };

        // Stage 2: Order / State-Pollution Ablation
        let prefix = capsule.env_file_table.worker_prefix_tests.clone();
        if !prefix.is_empty() {
            let mut tally = AxisTally::new(FlakeAxis::TestOrderPollution);
            let mut req = base.clone();
            req.stage = 2;
            req.worker_prefix_tests.clear();
            if let Some(pass) = ctx.probe(&req, "isolated (empty prefix)", &mut tally)? {
                let search = bisect_polluter(&mut ctx, &prefix)?;
                let evidence = format!(
                    "isolated execution without prefix {prefix:?} passed twice with event_hash '{}' while the prefixed replay fails; polluter search: {}",
                    pass.event_hash, search.note
                );
                return Ok(ctx.proven(
                    FlakeAxis::TestOrderPollution,
                    evidence,
                    pass,
                    None,
                    search.polluter,
                    &baseline_culprit,
                ));
            }
            book.close(tally);
            book.skip(
                FlakeAxis::BrittleTest,
                "worker prefix recorded: candidate-setter probing applies only to failures that occur in isolation",
            );
        } else {
            book.skip(
                FlakeAxis::TestOrderPollution,
                "no worker prefix tests recorded in the capsule",
            );
            if self.config.candidate_setters.is_empty() {
                book.skip(FlakeAxis::BrittleTest, "no candidate state setters configured");
            } else {
                let mut tally = AxisTally::new(FlakeAxis::BrittleTest);
                for setter in &self.config.candidate_setters {
                    let mut req = base.clone();
                    req.stage = 2;
                    req.worker_prefix_tests = vec![setter.clone()];
                    let label = format!("prefix [{setter}]");
                    if let Some(pass) = ctx.probe(&req, &label, &mut tally)? {
                        return Ok(ctx.proven(
                            FlakeAxis::BrittleTest,
                            format!(
                                "prefixing candidate state setter '{setter}' flipped the isolated failure to a confirmed pass"
                            ),
                            pass,
                            None,
                            Some(setter.clone()),
                            &baseline_culprit,
                        ));
                    }
                }
                book.close(tally);
            }
        }

        // Stage 3: Hash / RNG / Statistical Ablation
        let mut rng =
            SplitMix64::new(capsule.entropy_header.master_entropy_seed ^ STAGE3_RNG_SALT);
        let hash_probes = self.config.hash_rng_probes.max(1);
        let mut tally = AxisTally::new(FlakeAxis::CollectionHashOrder);
        for _ in 0..hash_probes {
            let mut new_salt = rng.next_u64() as i64;
            if Some(new_salt) == base.salt32l {
                new_salt = new_salt.wrapping_add(1);
            }
            let mut new_py_hash = ((rng.next_u64() % 4_294_967_295) + 1) as u32;
            if Some(new_py_hash) == base.python_hash_seed {
                new_py_hash = (new_py_hash % 4_294_967_295) + 1;
            }
            let mut req = base.clone();
            req.stage = 3;
            req.salt32l = Some(new_salt);
            req.python_hash_seed = Some(new_py_hash);
            let label = format!("salt32l={new_salt}, python_hash_seed={new_py_hash}");
            if let Some(pass) = ctx.probe(&req, &label, &mut tally)? {
                return Ok(ctx.proven(
                    FlakeAxis::CollectionHashOrder,
                    format!(
                        "perturbing hash seed ({label}) with fixed rng_seed flipped the failure to a confirmed pass"
                    ),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
        }
        book.close(tally);

        let rng_probes = self.config.hash_rng_probes.max(1);
        let statistical = looks_statistical(&signature, &capsule.failure_anchor.message);
        let rng_axis = if statistical {
            FlakeAxis::StatisticalHypothesis
        } else {
            FlakeAxis::UnseededRandomness
        };
        let mut tally = AxisTally::new(rng_axis);
        for _ in 0..rng_probes {
            let mut new_rng_seed = rng.next_u64();
            if new_rng_seed == base.rng_seed {
                new_rng_seed = new_rng_seed.wrapping_add(1);
            }
            let mut req = base.clone();
            req.stage = 3;
            req.rng_seed = new_rng_seed;
            let label = format!("rng_seed={new_rng_seed}");
            if let Some(pass) = ctx.probe(&req, &label, &mut tally)? {
                return Ok(ctx.proven(
                    rng_axis,
                    format!(
                        "perturbing rng_seed to {new_rng_seed} (hash seeds fixed) flipped the failure to a confirmed pass"
                    ),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
        }
        book.close(tally);

        // Stage 4: Clock / Timezone / Deadline Ablation
        let mut tally = AxisTally::new(FlakeAxis::TimeOrDeadlineMargin);
        for tz in ["UTC", "America/Los_Angeles", "Asia/Kolkata"] {
            if tz == base.timezone {
                continue;
            }
            let mut req = base.clone();
            req.stage = 4;
            req.timezone = tz.to_owned();
            let label = format!("timezone={tz}");
            if let Some(pass) = ctx.probe(&req, &label, &mut tally)? {
                return Ok(ctx.proven(
                    FlakeAxis::TimeOrDeadlineMargin,
                    format!(
                        "timezone ablation from '{}' to '{tz}' flipped the failure to a confirmed pass",
                        base.timezone
                    ),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
        }

        // +86_400s and US spring-forward DST jump boundary (2024-03-10T10:00:00Z)
        let candidate_epochs = [
            base.virtual_clock_epoch_ns
                .saturating_add(86_400_i64 * 1_000_000_000),
            1_710_064_800_000_000_000_i64,
        ];
        for epoch_ns in candidate_epochs {
            if epoch_ns == base.virtual_clock_epoch_ns {
                continue;
            }
            let mut req = base.clone();
            req.stage = 4;
            req.virtual_clock_epoch_ns = epoch_ns;
            let label = format!("virtual_clock_epoch_ns={epoch_ns}");
            if let Some(pass) = ctx.probe(&req, &label, &mut tally)? {
                return Ok(ctx.proven(
                    FlakeAxis::TimeOrDeadlineMargin,
                    format!(
                        "virtual clock epoch ablation from {} to {epoch_ns} flipped the failure to a confirmed pass",
                        base.virtual_clock_epoch_ns
                    ),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
        }

        // Queue-delay margin. The baseline runs at queue_delay_ms = 0 and is a
        // replay-stable matching failure, so it is the lower bracket: only the
        // "0 fails, larger delay passes" direction is observable. (A "0 passes"
        // observation would contradict the baseline and is never a proof.)
        let deadline_max = self.config.deadline_max_ms;
        if deadline_max > 0 && base.queue_delay_ms == 0 {
            let mut req = base.clone();
            req.stage = 4;
            req.queue_delay_ms = deadline_max;
            let label = format!("queue_delay_ms={deadline_max}");
            if let Some(pass_at_max) = ctx.probe(&req, &label, &mut tally)? {
                match bisect_deadline(&mut ctx, deadline_max, pass_at_max)? {
                    Ok((threshold, pass)) => {
                        return Ok(ctx.proven(
                            FlakeAxis::TimeOrDeadlineMargin,
                            format!(
                                "queue delay margin: queue_delay_ms={} fails with the baseline signature and queue_delay_ms={threshold} passes (confirmed twice); tau_star={threshold}ms",
                                threshold - 1
                            ),
                            pass,
                            Some(threshold),
                            None,
                            &baseline_culprit,
                        ));
                    }
                    Err(reason) => tally
                        .invalid
                        .push(format!("deadline bisection aborted: {reason}")),
                }
            }
        }
        book.close(tally);

        // Stage 5: Schedule / Memory-Visibility Ablation
        let mut tally = AxisTally::new(FlakeAxis::ThreadOrAsyncScheduleRace);
        for seed in 1..=(self.config.schedule_probes as u64) {
            let mut req = base.clone();
            req.stage = 5;
            req.schedule_seed = seed;
            req.stale_reads = false;
            let label = format!("schedule_seed={seed}");
            if let Some(pass) = ctx.probe(&req, &label, &mut tally)? {
                return Ok(ctx.proven(
                    FlakeAxis::ThreadOrAsyncScheduleRace,
                    format!(
                        "schedule interleaving probe schedule_seed={seed} flipped the failure to a confirmed pass"
                    ),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
        }
        if self.config.schedule_probes == 0 {
            book.skip(
                FlakeAxis::ThreadOrAsyncScheduleRace,
                "schedule_probes = 0: no schedule probe configured",
            );
        } else {
            book.close(tally);
        }

        let mut tally = AxisTally::new(FlakeAxis::JmmMemoryVisibility);
        {
            let mut req = base.clone();
            req.stage = 5;
            req.stale_reads = true;
            if let Some(pass) = ctx.probe(&req, "stale_reads=true", &mut tally)? {
                return Ok(ctx.proven(
                    FlakeAxis::JmmMemoryVisibility,
                    "enabling JMM stale_reads=true flipped the failure to a confirmed pass"
                        .to_owned(),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
        }
        book.close(tally);

        // Stage 6: External Wire / Fault Ablation
        if capsule.wire_frames.is_empty() {
            book.skip(
                FlakeAxis::ExternalIoOrNetworkFault,
                "no wire frames recorded in the capsule",
            );
        } else {
            let mut tally = AxisTally::new(FlakeAxis::ExternalIoOrNetworkFault);
            let mut req = base.clone();
            req.stage = 6;
            req.replay_wire_frames = false;
            if let Some(pass) = ctx.probe(&req, "replay_wire_frames=false", &mut tally)? {
                return Ok(ctx.proven(
                    FlakeAxis::ExternalIoOrNetworkFault,
                    format!(
                        "ablating {} recorded wire frames (replay_wire_frames=false) flipped the failure to a confirmed pass",
                        capsule.wire_frames.len()
                    ),
                    pass,
                    None,
                    None,
                    &baseline_culprit,
                ));
            }
            book.close(tally);
        }

        // A consistent bug can only be claimed when every applicable axis was
        // cleanly ablated. Check before spending the stage-7 executions.
        if !book.invalid.is_empty() || !book.different.is_empty() {
            let mut parts = Vec::new();
            for issue in &book.invalid {
                parts.push(format!("{:?} invalid ({})", issue.axis, issue.reason));
            }
            for issue in &book.different {
                parts.push(format!(
                    "{:?} different failure ({})",
                    issue.axis, issue.reason
                ));
            }
            return Ok(book.inconclusive(
                format!(
                    "no axis produced a confirmed flake, and a consistent bug cannot be claimed because these axes were not cleanly ablated: {}",
                    parts.join("; ")
                ),
                Vec::new(),
            ));
        }

        // Stage 7: Invariant Failure Proof (clean uninstrumented execution),
        // twice. An uninstrumented run may legitimately carry no event hash,
        // so identity is checked on class, signature and hash string.
        let stage7_req = StageRunRequest {
            stage: 7,
            target_id: base.target_id.clone(),
            worker_prefix_tests: Vec::new(),
            salt32l: base.salt32l,
            python_hash_seed: base.python_hash_seed,
            rng_seed: base.rng_seed,
            virtual_clock_epoch_ns: base.virtual_clock_epoch_ns,
            timezone: base.timezone.clone(),
            queue_delay_ms: 0,
            schedule_seed: 0,
            stale_reads: false,
            replay_wire_frames: false,
            uninstrumented: true,
        };
        let s7 = ctx.executor.execute(&stage7_req)?;
        match classify_probe(&s7, &stage7_req, &base, &signature, false) {
            ProbeClass::MatchingFailure => {}
            ProbeClass::VerifiedPass => {
                return Ok(book.inconclusive(
                    "stage 7 uninstrumented execution passed while instrumented replay failed"
                        .to_owned(),
                    s7.missing_boundaries,
                ));
            }
            ProbeClass::DifferentFailure { signature: sig7 } => {
                return Ok(book.inconclusive(
                    format!(
                        "stage 7 uninstrumented failure signature '{sig7}' differs from baseline '{signature}'"
                    ),
                    s7.missing_boundaries,
                ));
            }
            ProbeClass::Invalid { reason } => {
                return Ok(book.inconclusive(
                    format!("stage 7 uninstrumented execution is invalid evidence: {reason}"),
                    s7.missing_boundaries,
                ));
            }
        }
        let s7b = ctx.executor.execute(&stage7_req)?;
        let c7b = classify_probe(&s7b, &stage7_req, &base, &signature, false);
        if c7b != ProbeClass::MatchingFailure || s7b.event_hash != s7.event_hash {
            return Ok(book.inconclusive(
                format!(
                    "stage 7 uninstrumented execution is not reproducible: confirmation was {} with event_hash '{}' (first '{}')",
                    c7b.describe(),
                    s7b.event_hash,
                    s7.event_hash
                ),
                s7b.missing_boundaries,
            ));
        }

        Ok(FlakeVsConsistentVerdict::ProvenConsistentBug {
            signature,
            ablated_axes: book.ablated,
            culprit_loc: s7.culprit_loc.or(baseline_culprit),
            skipped_axes: book.skipped,
        })
    }
}

/// [`ProbeCtx`] holds the replay-stable baseline the probes are compared to.
struct ProbeCtx<'a, E: StageExecutor> {
    executor: &'a mut E,
    base: StageRunRequest,
    signature: String,
    fail_twin_hash: String,
}

type Checked<T> = std::result::Result<T, String>;

impl<E: StageExecutor> ProbeCtx<'_, E> {
    fn run(&mut self, req: &StageRunRequest) -> Result<(ProbeClass, StageRunOutcome)> {
        let out = self.executor.execute(req)?;
        let class = classify_probe(&out, req, &self.base, &self.signature, true);
        Ok((class, out))
    }

    fn run_prefix(&mut self, tests: &[String]) -> Result<ProbeClass> {
        let mut req = self.base.clone();
        req.stage = 2;
        req.worker_prefix_tests = tests.to_vec();
        Ok(self.run(&req)?.0)
    }

    /// Runs one probe on an axis. Returns the pass twin only for a confirmed
    /// `VerifiedPass`; everything else is recorded on the tally.
    fn probe(
        &mut self,
        req: &StageRunRequest,
        label: &str,
        tally: &mut AxisTally,
    ) -> Result<Option<StageRunOutcome>> {
        let (class, out) = self.run(req)?;
        tally.record(label, &class);
        if class != ProbeClass::VerifiedPass {
            return Ok(None);
        }
        match self.confirm_pass(req, out)? {
            Ok(pass) => Ok(Some(pass)),
            Err(reason) => {
                tally.invalid.push(format!("{label}: {reason}"));
                Ok(None)
            }
        }
    }

    /// A pass twin must differ from the fail twin and be reproduced by a
    /// second execution of the identical request with the same event hash.
    fn confirm_pass(
        &mut self,
        req: &StageRunRequest,
        first: StageRunOutcome,
    ) -> Result<Checked<StageRunOutcome>> {
        if first.event_hash == self.fail_twin_hash {
            return Ok(Err(format!(
                "pass twin event_hash '{}' equals the fail twin hash: the passing execution is not a distinct replayed twin",
                first.event_hash
            )));
        }
        let (class, second) = self.run(req)?;
        match class {
            ProbeClass::VerifiedPass if second.event_hash == first.event_hash => Ok(Ok(first)),
            ProbeClass::VerifiedPass => Ok(Err(format!(
                "unconfirmed pass: confirmation run passed with event_hash '{}' != '{}' (pass twin not replay-stable)",
                second.event_hash, first.event_hash
            ))),
            other => Ok(Err(format!(
                "unconfirmed pass: confirmation run of the identical request was {}",
                other.describe()
            ))),
        }
    }

    fn proven(
        &self,
        axis: FlakeAxis,
        evidence: String,
        pass: StageRunOutcome,
        threshold_ms: Option<u64>,
        polluter: Option<String>,
        baseline_culprit: &Option<String>,
    ) -> FlakeVsConsistentVerdict {
        FlakeVsConsistentVerdict::ProvenFlake {
            axis,
            evidence,
            pass_twin_hash: pass.event_hash,
            fail_twin_hash: self.fail_twin_hash.clone(),
            threshold_ms,
            polluter,
            culprit_loc: pass.culprit_loc.or_else(|| baseline_culprit.clone()),
        }
    }
}

/// Per-axis accumulation of probe classes.
struct AxisTally {
    axis: FlakeAxis,
    matching: usize,
    invalid: Vec<String>,
    different: Vec<String>,
}

impl AxisTally {
    fn new(axis: FlakeAxis) -> Self {
        Self {
            axis,
            matching: 0,
            invalid: Vec::new(),
            different: Vec::new(),
        }
    }

    fn record(&mut self, label: &str, class: &ProbeClass) {
        match class {
            ProbeClass::MatchingFailure => self.matching += 1,
            ProbeClass::DifferentFailure { signature } => self
                .different
                .push(format!("{label}: failed with different signature '{signature}'")),
            ProbeClass::Invalid { reason } => self.invalid.push(format!("{label}: {reason}")),
            ProbeClass::VerifiedPass => {}
        }
    }
}

#[derive(Default)]
struct AxisBook {
    ablated: Vec<FlakeAxis>,
    invalid: Vec<AxisIssue>,
    different: Vec<AxisIssue>,
    skipped: Vec<AxisIssue>,
}

impl AxisBook {
    fn close(&mut self, tally: AxisTally) {
        if !tally.invalid.is_empty() {
            let mut reasons = tally.invalid;
            reasons.extend(tally.different);
            self.invalid.push(AxisIssue {
                axis: tally.axis,
                reason: reasons.join("; "),
            });
        } else if !tally.different.is_empty() {
            self.different.push(AxisIssue {
                axis: tally.axis,
                reason: tally.different.join("; "),
            });
        } else if tally.matching > 0 {
            if !self.ablated.contains(&tally.axis) {
                self.ablated.push(tally.axis);
            }
        } else {
            self.invalid.push(AxisIssue {
                axis: tally.axis,
                reason: "no probe on this axis produced evidence".to_owned(),
            });
        }
    }

    fn skip(&mut self, axis: FlakeAxis, reason: &str) {
        self.skipped.push(AxisIssue {
            axis,
            reason: reason.to_owned(),
        });
    }

    fn inconclusive(
        &self,
        reason: String,
        missing_boundaries: Vec<String>,
    ) -> FlakeVsConsistentVerdict {
        FlakeVsConsistentVerdict::Inconclusive {
            reason,
            missing_boundaries,
            ablated_axes: self.ablated.clone(),
            invalid_axes: self.invalid.clone(),
            different_failure_axes: self.different.clone(),
            skipped_axes: self.skipped.clone(),
        }
    }
}

/// Bisects the queue-delay margin between the baseline (delay 0, matching
/// failure) and a confirmed pass at `max`. Only matching failures and
/// verified passes move the bracket; anything else aborts with a reason. The
/// returned threshold's pass is confirmed by a second identical execution.
fn bisect_deadline<E: StageExecutor>(
    ctx: &mut ProbeCtx<'_, E>,
    max: u64,
    pass_at_max: StageRunOutcome,
) -> Result<Checked<(u64, StageRunOutcome)>> {
    let mut req = ctx.base.clone();
    req.stage = 4;
    let mut lo = 0u64;
    let mut hi = max;
    let mut hi_pass = pass_at_max;
    let mut hi_confirmed = true;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        req.queue_delay_ms = mid;
        let (class, out) = ctx.run(&req)?;
        match class {
            ProbeClass::VerifiedPass => {
                hi = mid;
                hi_pass = out;
                hi_confirmed = false;
            }
            ProbeClass::MatchingFailure => lo = mid,
            other => {
                return Ok(Err(format!(
                    "midpoint queue_delay_ms={mid} was {}; no threshold is reported",
                    other.describe()
                )));
            }
        }
    }
    if !hi_confirmed {
        req.queue_delay_ms = hi;
        match ctx.confirm_pass(&req, hi_pass)? {
            Ok(pass) => hi_pass = pass,
            Err(reason) => return Ok(Err(format!("pass at queue_delay_ms={hi}: {reason}"))),
        }
    }
    Ok(Ok((hi, hi_pass)))
}
fn baseline_request(capsule: &CapsuleV2) -> StageRunRequest {
    StageRunRequest {
        stage: 1,
        target_id: capsule.failure_anchor.target_id.clone(),
        worker_prefix_tests: capsule.env_file_table.worker_prefix_tests.clone(),
        salt32l: capsule.entropy_header.salt32l,
        python_hash_seed: capsule.entropy_header.python_hash_seed,
        rng_seed: capsule.entropy_header.master_entropy_seed,
        virtual_clock_epoch_ns: capsule.entropy_header.virtual_clock_epoch_ns,
        timezone: capsule.entropy_header.timezone.clone(),
        queue_delay_ms: 0,
        schedule_seed: 0,
        stale_reads: false,
        replay_wire_frames: !capsule.wire_frames.is_empty(),
        uninstrumented: false,
    }
}

/// The capsule anchor's signature, or `None` when the anchor carries no
/// exception class, message or frame (nothing to compare against).
fn anchor_signature(capsule: &CapsuleV2) -> Option<String> {
    let a = &capsule.failure_anchor;
    let empty = a.exception_class.trim().is_empty()
        && a.message.trim().is_empty()
        && a.stack_frames.iter().all(|f| f.trim().is_empty());
    (!empty).then(|| capsule.failure_signature())
}

fn nonempty_signature(outcome: &StageRunOutcome) -> Option<&str> {
    outcome
        .failure_signature
        .as_deref()
        .filter(|s| !s.trim().is_empty())
}

/// Classifies one execution against the baseline request and signature.
/// `require_event_hash` is false only for the uninstrumented stage-7 run.
pub fn classify_probe(
    outcome: &StageRunOutcome,
    req: &StageRunRequest,
    baseline: &StageRunRequest,
    baseline_signature: &str,
    require_event_hash: bool,
) -> ProbeClass {
    if let Some(err) = &outcome.harness_error {
        return ProbeClass::Invalid {
            reason: format!("harness error: {err}"),
        };
    }
    if !outcome.missing_boundaries.is_empty() {
        return ProbeClass::Invalid {
            reason: format!("missing boundaries {:?}", outcome.missing_boundaries),
        };
    }
    if require_event_hash && outcome.event_hash.trim().is_empty() {
        return ProbeClass::Invalid {
            reason: "empty event_hash".to_owned(),
        };
    }
    if let Err(reason) = engagement_check(req, baseline, outcome.applied.as_ref()) {
        return ProbeClass::Invalid { reason };
    }
    if outcome.passed {
        return ProbeClass::VerifiedPass;
    }
    match nonempty_signature(outcome) {
        None => ProbeClass::Invalid {
            reason: "failure without a signature".to_owned(),
        },
        Some(sig) if sig == baseline_signature => ProbeClass::MatchingFailure,
        Some(sig) => ProbeClass::DifferentFailure {
            signature: sig.to_owned(),
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Knob {
    WorkerPrefixTests,
    Salt32l,
    PythonHashSeed,
    RngSeed,
    VirtualClockEpochNs,
    Timezone,
    QueueDelayMs,
    ScheduleSeed,
    StaleReads,
    ReplayWireFrames,
    Uninstrumented,
}

const ALL_KNOBS: [Knob; 11] = [
    Knob::WorkerPrefixTests,
    Knob::Salt32l,
    Knob::PythonHashSeed,
    Knob::RngSeed,
    Knob::VirtualClockEpochNs,
    Knob::Timezone,
    Knob::QueueDelayMs,
    Knob::ScheduleSeed,
    Knob::StaleReads,
    Knob::ReplayWireFrames,
    Knob::Uninstrumented,
];

impl Knob {
    fn name(self) -> &'static str {
        match self {
            Knob::WorkerPrefixTests => "worker_prefix_tests",
            Knob::Salt32l => "salt32l",
            Knob::PythonHashSeed => "python_hash_seed",
            Knob::RngSeed => "rng_seed",
            Knob::VirtualClockEpochNs => "virtual_clock_epoch_ns",
            Knob::Timezone => "timezone",
            Knob::QueueDelayMs => "queue_delay_ms",
            Knob::ScheduleSeed => "schedule_seed",
            Knob::StaleReads => "stale_reads",
            Knob::ReplayWireFrames => "replay_wire_frames",
            Knob::Uninstrumented => "uninstrumented",
        }
    }

    fn requested(self, r: &StageRunRequest) -> Option<String> {
        match self {
            Knob::WorkerPrefixTests => Some(format!("{:?}", r.worker_prefix_tests)),
            Knob::Salt32l => r.salt32l.map(|v| v.to_string()),
            Knob::PythonHashSeed => r.python_hash_seed.map(|v| v.to_string()),
            Knob::RngSeed => Some(r.rng_seed.to_string()),
            Knob::VirtualClockEpochNs => Some(r.virtual_clock_epoch_ns.to_string()),
            Knob::Timezone => Some(format!("{:?}", r.timezone)),
            Knob::QueueDelayMs => Some(r.queue_delay_ms.to_string()),
            Knob::ScheduleSeed => Some(r.schedule_seed.to_string()),
            Knob::StaleReads => Some(r.stale_reads.to_string()),
            Knob::ReplayWireFrames => Some(r.replay_wire_frames.to_string()),
            Knob::Uninstrumented => Some(r.uninstrumented.to_string()),
        }
    }

    fn reported(self, a: &AppliedKnobs) -> Option<String> {
        match self {
            Knob::WorkerPrefixTests => a.worker_prefix_tests.as_ref().map(|v| format!("{v:?}")),
            Knob::Salt32l => a.salt32l.map(|v| v.to_string()),
            Knob::PythonHashSeed => a.python_hash_seed.map(|v| v.to_string()),
            Knob::RngSeed => a.rng_seed.map(|v| v.to_string()),
            Knob::VirtualClockEpochNs => a.virtual_clock_epoch_ns.map(|v| v.to_string()),
            Knob::Timezone => a.timezone.as_ref().map(|v| format!("{v:?}")),
            Knob::QueueDelayMs => a.queue_delay_ms.map(|v| v.to_string()),
            Knob::ScheduleSeed => a.schedule_seed.map(|v| v.to_string()),
            Knob::StaleReads => a.stale_reads.map(|v| v.to_string()),
            Knob::ReplayWireFrames => a.replay_wire_frames.map(|v| v.to_string()),
            Knob::Uninstrumented => a.uninstrumented.map(|v| v.to_string()),
        }
    }

    fn is_hash_seed(self) -> bool {
        matches!(self, Knob::Salt32l | Knob::PythonHashSeed)
    }
}

/// Checks the executor's receipt against the request: every reported knob
/// must equal what was requested (so no other axis drifted), and every knob
/// the request changed relative to the baseline must be reported. For the
/// hash axis one of `salt32l` / `python_hash_seed` suffices, since a JVM
/// worker applies only the former and a Python worker only the latter.
fn engagement_check(
    req: &StageRunRequest,
    baseline: &StageRunRequest,
    receipt: Option<&AppliedKnobs>,
) -> Checked<()> {
    if let Some(applied) = receipt {
        for knob in ALL_KNOBS {
            if let Some(got) = knob.reported(applied) {
                let want = knob.requested(req);
                if want.as_deref() != Some(got.as_str()) {
                    return Err(format!(
                        "receipt shows {}={got} but {} was requested",
                        knob.name(),
                        want.unwrap_or_else(|| "<unset>".to_owned())
                    ));
                }
            }
        }
    }
    let changed: Vec<Knob> = ALL_KNOBS
        .into_iter()
        .filter(|k| k.requested(req) != k.requested(baseline))
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let Some(applied) = receipt else {
        let names: Vec<&str> = changed.iter().map(|k| k.name()).collect();
        return Err(format!(
            "axis not engaged: no engagement receipt for changed {}",
            names.join(", ")
        ));
    };
    let hash_knobs: Vec<Knob> = changed.iter().copied().filter(|k| k.is_hash_seed()).collect();
    if !hash_knobs.is_empty() && hash_knobs.iter().all(|k| k.reported(applied).is_none()) {
        return Err(
            "axis not engaged: receipt shows neither the requested salt32l nor python_hash_seed"
                .to_owned(),
        );
    }
    for knob in changed.into_iter().filter(|k| !k.is_hash_seed()) {
        if knob.reported(applied).is_none() {
            return Err(format!(
                "axis not engaged: receipt does not show the requested {}={}",
                knob.name(),
                knob.requested(req).unwrap_or_else(|| "<unset>".to_owned())
            ));
        }
    }
    Ok(())
}

fn looks_statistical(signature: &str, message: &str) -> bool {
    const INDICATORS: &[&str] = &[
        "p-value",
        "p_value",
        "pvalue",
        "chi-square",
        "chi_square",
        "chisquare",
        "ks-test",
        "ks_test",
        "kstest",
        "statistical",
        "hypothesis",
        "confidence",
        "tolerance",
        "alpha",
    ];
    let combined = format!("{signature}\n{message}").to_ascii_lowercase();
    INDICATORS.iter().any(|kw| combined.contains(kw))
}

struct PolluterSearch {
    polluter: Option<String>,
    note: String,
}

/// Bisects the recorded prefix (which fails, with the empty prefix already
/// confirmed passing). Only a matching failure moves into a half; an invalid
/// or different-failure half aborts with no polluter named. A single-test
/// result is confirmed by re-running prefix = [that test].
fn bisect_polluter<E: StageExecutor>(
    ctx: &mut ProbeCtx<'_, E>,
    prefix: &[String],
) -> Result<PolluterSearch> {
    let abort = |tests: &[String], class: &ProbeClass| PolluterSearch {
        polluter: None,
        note: format!(
            "aborted, no polluter named: prefix {tests:?} was {}",
            class.describe()
        ),
    };
    let mut candidates = prefix;
    while candidates.len() > 1 {
        let (left, right) = candidates.split_at(candidates.len() / 2);
        match ctx.run_prefix(left)? {
            ProbeClass::MatchingFailure => {
                candidates = left;
                continue;
            }
            ProbeClass::VerifiedPass => {}
            other => return Ok(abort(left, &other)),
        }
        match ctx.run_prefix(right)? {
            ProbeClass::MatchingFailure => {
                candidates = right;
                continue;
            }
            ProbeClass::VerifiedPass => {
                // Both halves passed once; confirm each before naming the
                // interaction set (a single pass is never evidence).
                for half in [left, right] {
                    let again = ctx.run_prefix(half)?;
                    if again != ProbeClass::VerifiedPass {
                        return Ok(PolluterSearch {
                            polluter: None,
                            note: format!(
                                "aborted, no polluter named: half {half:?} passed once but its confirmation was {}",
                                again.describe()
                            ),
                        });
                    }
                }
                return Ok(PolluterSearch {
                    polluter: Some(candidates.join(",")),
                    note: format!(
                        "prefix {candidates:?} fails but each half passes (each confirmed twice): interaction across both halves"
                    ),
                });
            }
            other => return Ok(abort(right, &other)),
        }
    }
    let Some(single) = candidates.first() else {
        return Ok(PolluterSearch {
            polluter: None,
            note: "empty prefix".to_owned(),
        });
    };
    let only = std::slice::from_ref(single);
    match ctx.run_prefix(only)? {
        ProbeClass::MatchingFailure => Ok(PolluterSearch {
            polluter: Some(single.clone()),
            note: format!(
                "confirmed: prefix [{single}] fails with the baseline signature and the empty prefix passes"
            ),
        }),
        other => Ok(abort(only, &other)),
    }
}

// ---------------------------------------------------------------------------
// Comprehensive Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_capsule() -> CapsuleV2 {
        let mut env_vars = BTreeMap::new();
        env_vars.insert("JAVA_HOME".to_owned(), "/opt/jdk-21".to_owned());
        env_vars.insert("LANG".to_owned(), "en_US.UTF-8".to_owned());

        let mut sys_props = BTreeMap::new();
        sys_props.insert("user.timezone".to_owned(), "UTC".to_owned());
        sys_props.insert("file.encoding".to_owned(), "UTF-8".to_owned());

        CapsuleV2 {
            sync_ring: vec![
                SyncRingEntry {
                    thread_id: 1,
                    lamport_clock: 10,
                    op_kind: SyncOpKind::Lock,
                    resource_id: 0xDEAD_BEEF,
                    site_id: 101,
                },
                SyncRingEntry {
                    thread_id: 2,
                    lamport_clock: 11,
                    op_kind: SyncOpKind::VolatileWrite,
                    resource_id: 0xCAFE_BABE,
                    site_id: 202,
                },
                SyncRingEntry {
                    thread_id: 2,
                    lamport_clock: 12,
                    op_kind: SyncOpKind::Await,
                    resource_id: 0x0001_0002,
                    site_id: 303,
                },
            ],
            entropy_header: EntropyHeader {
                master_entropy_seed: 0x1234_5678_9ABC_DEF0,
                salt32l: Some(42),
                python_hash_seed: Some(1337),
                virtual_clock_epoch_ns: 1_700_000_000_000_000_000,
                timezone: "UTC".to_owned(),
                locale: "en_US.UTF-8".to_owned(),
            },
            clock_rng_entries: vec![
                ClockRngEntry {
                    seq: 1,
                    thread_id: 1,
                    kind: ClockRngKind::SystemClock,
                    site_id: 11,
                    value_u64: 1_700_000_000_000,
                    value_i64: 1_700_000_000_000,
                },
                ClockRngEntry {
                    seq: 2,
                    thread_id: 2,
                    kind: ClockRngKind::HashSalt,
                    site_id: 22,
                    value_u64: 42,
                    value_i64: 42,
                },
            ],
            wire_frames: vec![
                WireFrame {
                    conn_id: 7,
                    protocol: WireProtocol::Http,
                    direction: WireDirection::Inbound,
                    seq: 1,
                    payload_bytes: b"HTTP/1.1 503 Service Unavailable\r\n\r\n".to_vec(),
                },
                WireFrame {
                    conn_id: 8,
                    protocol: WireProtocol::Jdbc,
                    direction: WireDirection::Outbound,
                    seq: 2,
                    payload_bytes: vec![0, 1, 2, 3, 255],
                },
            ],
            env_file_table: EnvFileTable {
                env_vars,
                sys_props,
                workspace_files_read: vec![
                    "src/b.java".to_owned(),
                    "src/a.java".to_owned(),
                    "src/b.java".to_owned(),
                ],
                worker_prefix_tests: vec![
                    "TestAlpha".to_owned(),
                    "TestBeta".to_owned(),
                    "TestGamma".to_owned(),
                ],
            },
            failure_anchor: FailureAnchor {
                target_id: "com.example.OrderTest#testRace".to_owned(),
                exception_class: "java.lang.AssertionError".to_owned(),
                message: "expected 1 but got 0".to_owned(),
                stack_frames: vec![
                    "com.example.OrderTest.testRace(OrderTest.java:42)".to_owned(),
                    "org.junit.Assert.fail(Assert.java:89)".to_owned(),
                ],
                frozen_before_teardown: true,
                sampled_threads: vec![SampledThread {
                    thread_id: 1,
                    name: "main".to_owned(),
                    state: "RUNNABLE".to_owned(),
                    stack_frames: vec!["OrderTest.java:42".to_owned()],
                }],
            },
            site_table: BTreeMap::new(),
        }
    }

    #[test]
    fn binary_roundtrip_determinism_and_file_io() {
        let mut cap = sample_capsule();
        cap.env_file_table.deduplicate_files();
        assert_eq!(
            cap.env_file_table.workspace_files_read,
            vec!["src/a.java".to_owned(), "src/b.java".to_owned()]
        );
        // worker_prefix_tests order must remain untouched
        assert_eq!(
            cap.env_file_table.worker_prefix_tests,
            vec!["TestAlpha", "TestBeta", "TestGamma"]
        );

        let b1 = cap.encode_binary();
        let b2 = cap.encode_binary();
        assert_eq!(b1, b2, "binary encoding must be 100% deterministic");
        assert_eq!(&b1[..8], CAPSULE_V2_MAGIC);
        assert_eq!(CAPSULE_V2_SCHEMA_VERSION, "rewind-capsule/v2");

        let decoded = CapsuleV2::decode_binary(&b1).expect("decode should succeed");
        assert_eq!(decoded, cap);
        assert_eq!(decoded.content_sha256(), cap.content_sha256());
        assert_eq!(
            cap.failure_signature(),
            "java.lang.AssertionError:expected 1 but got 0:com.example.OrderTest.testRace(OrderTest.java:42)"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("capsule-v2.bin");
        cap.write_binary_file(&path).expect("write file");
        let from_file = CapsuleV2::read_binary_file(&path).expect("read file");
        assert_eq!(from_file, cap);

        // JSON serialization check via serde_json
        let json = serde_json::to_string(&cap).expect("serialize json");
        let from_json: CapsuleV2 = serde_json::from_str(&json).expect("deserialize json");
        assert_eq!(from_json, cap);
    }

    #[test]
    fn enum_discriminants_roundtrip() {
        for v in 1..=10 {
            let k = SyncOpKind::from_u8(v).expect("valid SyncOpKind");
            assert_eq!(k.as_u8(), v);
        }
        assert!(SyncOpKind::from_u8(0).is_none());
        assert!(SyncOpKind::from_u8(11).is_none());

        for v in 1..=6 {
            let k = ClockRngKind::from_u8(v).expect("valid ClockRngKind");
            assert_eq!(k.as_u8(), v);
        }
        assert!(ClockRngKind::from_u8(0).is_none());

        for v in 1..=5 {
            let k = WireProtocol::from_u8(v).expect("valid WireProtocol");
            assert_eq!(k.as_u8(), v);
        }
        assert!(WireProtocol::from_u8(9).is_none());

        for v in 1..=2 {
            let k = WireDirection::from_u8(v).expect("valid WireDirection");
            assert_eq!(k.as_u8(), v);
        }
        assert!(WireDirection::from_u8(3).is_none());
    }

    #[test]
    fn corruption_detection() {
        let cap = sample_capsule();
        let valid = cap.encode_binary();

        // 1. Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(CapsuleV2::decode_binary(&bad_magic).is_err());

        // 2. Bad version
        let mut bad_ver = valid.clone();
        bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
        assert!(CapsuleV2::decode_binary(&bad_ver).is_err());

        // 3. Flipped bit in payload -> SHA-256 footer mismatch
        let mut flipped = valid.clone();
        let mid = valid.len() / 2;
        flipped[mid] ^= 0x01;
        let err = CapsuleV2::decode_binary(&flipped).unwrap_err().to_string();
        assert!(err.contains("SHA-256"), "unexpected error: {err}");

        // 4. Truncated buffer
        assert!(CapsuleV2::decode_binary(&valid[..20]).is_err());
        assert!(CapsuleV2::decode_binary(&valid[..valid.len() - 1]).is_err());

        // 5. Invalid enum tag with recomputed valid SHA-256 footer
        let mut bad_enum = valid.clone();
        // Slab 1 starts at offset 16 (tag=1, len=4bytes), then count(4bytes), then thread_id(8) + lamport(8) + op_kind(1) -> offset 16 + 5 + 4 + 16 = 41
        bad_enum[41] = 250;
        let body_len = bad_enum.len() - 32;
        let new_digest: [u8; 32] = Sha256::digest(&bad_enum[..body_len]).into();
        bad_enum[body_len..].copy_from_slice(&new_digest);
        let enum_err = CapsuleV2::decode_binary(&bad_enum).unwrap_err().to_string();
        assert!(
            enum_err.contains("SyncOpKind"),
            "expected invalid SyncOpKind error, got: {enum_err}"
        );

        // 6. Unknown slab tag with valid SHA-256 footer
        let mut bad_slab = valid.clone();
        bad_slab[16] = 99;
        let new_digest2: [u8; 32] = Sha256::digest(&bad_slab[..body_len]).into();
        bad_slab[body_len..].copy_from_slice(&new_digest2);
        let slab_err = CapsuleV2::decode_binary(&bad_slab).unwrap_err().to_string();
        assert!(
            slab_err.contains("slab tag"),
            "expected unknown slab tag error, got: {slab_err}"
        );
    }

    #[test]
    fn site_table_slab6_encode_decode_roundtrip_and_resolve_site() {
        let mut cap = sample_capsule();
        // Insert out of order to verify deterministic ascending u32 serialization.
        cap.site_table.insert(
            303,
            "com.example.OrderService.awaitReady(OrderService.java:88)".to_owned(),
        );
        cap.site_table.insert(
            101,
            "com.example.OrderService.lockOrder(OrderService.java:42)".to_owned(),
        );
        cap.site_table.insert(
            202,
            "com.example.OrderService.writeState(OrderService.java:64)".to_owned(),
        );

        let b1 = cap.encode_binary();
        let b2 = cap.encode_binary();
        assert_eq!(b1, b2, "6-slab encoding must be deterministic");

        let slab_count = u32::from_le_bytes(b1[12..16].try_into().unwrap());
        assert_eq!(slab_count, MAX_SLAB_COUNT);

        // Inspect raw slabs to verify Slab 6 tag and ascending u32 site_id wire order.
        let body = &b1[HEADER_LEN..b1.len() - FOOTER_LEN];
        let mut off = 0usize;
        let mut tags = Vec::new();
        let mut slab6_payload: Option<&[u8]> = None;
        while off < body.len() {
            let tag = body[off];
            let len = u32::from_le_bytes(body[off + 1..off + 5].try_into().unwrap()) as usize;
            let payload = &body[off + 5..off + 5 + len];
            tags.push(tag);
            if tag == SLAB_TAG_SITE_TABLE {
                slab6_payload = Some(payload);
            }
            off += 5 + len;
        }
        assert_eq!(tags, vec![1, 2, 3, 4, 5, SLAB_TAG_SITE_TABLE]);

        let s6 = slab6_payload.expect("slab 6 payload present");
        let mut sr = BinaryReader::new(s6);
        let entry_count = sr.read_u32().expect("site_table count");
        assert_eq!(entry_count, 3);
        let mut wire_ids = Vec::new();
        for _ in 0..entry_count {
            wire_ids.push(sr.read_u32().expect("site_id"));
            let _ = sr.read_string().expect("symbol");
        }
        sr.finish().expect("slab 6 consumed cleanly");
        assert_eq!(wire_ids, vec![101, 202, 303]);

        let decoded = CapsuleV2::decode_binary(&b1).expect("decode 6-slab capsule");
        assert_eq!(decoded, cap);
        assert_eq!(decoded.content_sha256(), cap.content_sha256());
        assert_eq!(
            decoded.resolve_site(101),
            Some("com.example.OrderService.lockOrder(OrderService.java:42)")
        );
        assert_eq!(
            decoded.resolve_site(202),
            Some("com.example.OrderService.writeState(OrderService.java:64)")
        );
        assert_eq!(
            decoded.resolve_site(303),
            Some("com.example.OrderService.awaitReady(OrderService.java:88)")
        );
        assert_eq!(decoded.resolve_site(999), None);

        // JSON serde round-trip preserves site_table.
        let json = serde_json::to_string(&cap).expect("serialize json");
        assert!(json.contains("siteTable"));
        let from_json: CapsuleV2 = serde_json::from_str(&json).expect("deserialize json");
        assert_eq!(from_json, cap);
    }

    #[test]
    fn five_slab_capsule_without_site_table_remains_backward_compatible() {
        let cap = sample_capsule();
        assert!(cap.site_table.is_empty());

        let encoded = cap.encode_binary();
        let slab_count = u32::from_le_bytes(encoded[12..16].try_into().unwrap());
        assert_eq!(slab_count, SLAB_COUNT);

        let body = &encoded[HEADER_LEN..encoded.len() - FOOTER_LEN];
        let mut off = 0usize;
        let mut tags = Vec::new();
        while off < body.len() {
            let tag = body[off];
            let len = u32::from_le_bytes(body[off + 1..off + 5].try_into().unwrap()) as usize;
            tags.push(tag);
            off += 5 + len;
        }
        assert_eq!(tags, vec![1, 2, 3, 4, 5]);

        let decoded = CapsuleV2::decode_binary(&encoded).expect("decode 5-slab capsule");
        assert_eq!(decoded, cap);
        assert!(decoded.site_table.is_empty());
        assert_eq!(decoded.resolve_site(101), None);

        // Empty site_table is omitted from JSON and defaults cleanly on deserialize.
        let json = serde_json::to_string(&cap).expect("serialize json");
        assert!(!json.contains("siteTable"));
        let from_json: CapsuleV2 = serde_json::from_str(&json).expect("deserialize json");
        assert_eq!(from_json, cap);
    }

    #[test]
    fn slab6_rejects_duplicate_tag_and_invalid_slab_count() {
        let mut cap = sample_capsule();
        cap.site_table
            .insert(101, "com.example.OrderTest.testRace(OrderTest.java:42)".to_owned());
        let valid6 = cap.encode_binary();

        let rehash = |buf: &mut [u8]| {
            let body_len = buf.len() - FOOTER_LEN;
            let digest: [u8; 32] = Sha256::digest(&buf[..body_len]).into();
            buf[body_len..].copy_from_slice(&digest);
        };

        // 1. slab_count == 7 rejected
        let mut count7 = valid6.clone();
        count7[12..16].copy_from_slice(&7u32.to_le_bytes());
        rehash(&mut count7);
        let err7 = CapsuleV2::decode_binary(&count7).unwrap_err().to_string();
        assert!(err7.contains("slab count"), "unexpected error: {err7}");

        // 2. slab_count == 4 rejected
        let mut count4 = valid6.clone();
        count4[12..16].copy_from_slice(&4u32.to_le_bytes());
        rehash(&mut count4);
        let err4 = CapsuleV2::decode_binary(&count4).unwrap_err().to_string();
        assert!(err4.contains("slab count"), "unexpected error: {err4}");

        // Extract raw slab slices from valid6 to craft duplicate/unknown/missing slab cases.
        let body = &valid6[HEADER_LEN..valid6.len() - FOOTER_LEN];
        let mut off = 0usize;
        let mut slabs: Vec<&[u8]> = Vec::new();
        while off < body.len() {
            let len = u32::from_le_bytes(body[off + 1..off + 5].try_into().unwrap()) as usize;
            let end = off + 5 + len;
            slabs.push(&body[off..end]);
            off = end;
        }
        assert_eq!(slabs.len(), 6);

        let build_raw = |slab_count: u32, chosen: &[&[u8]]| -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(CAPSULE_V2_MAGIC);
            out.extend_from_slice(&CAPSULE_V2_VERSION.to_le_bytes());
            out.extend_from_slice(&slab_count.to_le_bytes());
            for s in chosen {
                out.extend_from_slice(s);
            }
            let digest: [u8; 32] = Sha256::digest(&out).into();
            out.extend_from_slice(&digest);
            out
        };

        // 3. Duplicate tag 6 rejected
        let dup6 = build_raw(6, &[slabs[0], slabs[1], slabs[2], slabs[3], slabs[5], slabs[5]]);
        let dup_err = CapsuleV2::decode_binary(&dup6).unwrap_err().to_string();
        assert!(
            dup_err.contains("duplicate capsule-v2 slab tag: 6"),
            "unexpected error: {dup_err}"
        );

        // 4. Unknown tag 7 rejected
        let mut tag7 = slabs[5].to_vec();
        tag7[0] = 7;
        let bad_tag7 = build_raw(6, &[slabs[0], slabs[1], slabs[2], slabs[3], slabs[4], &tag7]);
        let tag7_err = CapsuleV2::decode_binary(&bad_tag7).unwrap_err().to_string();
        assert!(
            tag7_err.contains("unknown capsule-v2 slab tag: 7"),
            "unexpected error: {tag7_err}"
        );

        // 5. slab_count == 5 with tag 6 substituting for required slab 5 rejected
        let missing5 = build_raw(5, &[slabs[0], slabs[1], slabs[2], slabs[3], slabs[5]]);
        let miss_err = CapsuleV2::decode_binary(&missing5).unwrap_err().to_string();
        assert!(
            miss_err.contains("missing slab 5"),
            "unexpected error: {miss_err}"
        );
    }

    struct FnExecutor<F>(F);
    impl<F> StageExecutor for FnExecutor<F>
    where
        F: FnMut(&StageRunRequest) -> Result<StageRunOutcome>,
    {
        fn execute(&mut self, req: &StageRunRequest) -> Result<StageRunOutcome> {
            self.0(req)
        }
    }

    /// Receipt of an honest executor: it applied exactly what was requested.
    fn honest(req: &StageRunRequest) -> AppliedKnobs {
        AppliedKnobs {
            worker_prefix_tests: Some(req.worker_prefix_tests.clone()),
            salt32l: req.salt32l,
            python_hash_seed: req.python_hash_seed,
            rng_seed: Some(req.rng_seed),
            virtual_clock_epoch_ns: Some(req.virtual_clock_epoch_ns),
            timezone: Some(req.timezone.clone()),
            queue_delay_ms: Some(req.queue_delay_ms),
            schedule_seed: Some(req.schedule_seed),
            stale_reads: Some(req.stale_reads),
            replay_wire_frames: Some(req.replay_wire_frames),
            uninstrumented: Some(req.uninstrumented),
        }
    }

    fn pass_outcome(req: &StageRunRequest, hash: &str) -> StageRunOutcome {
        StageRunOutcome {
            passed: true,
            event_hash: hash.to_owned(),
            applied: Some(honest(req)),
            ..Default::default()
        }
    }

    fn fail_outcome(
        req: &StageRunRequest,
        sig: &str,
        hash: &str,
        culprit: Option<&str>,
    ) -> StageRunOutcome {
        StageRunOutcome {
            passed: false,
            failure_signature: Some(sig.to_owned()),
            event_hash: hash.to_owned(),
            culprit_loc: culprit.map(str::to_owned),
            applied: Some(honest(req)),
            ..Default::default()
        }
    }

    fn harness_outcome(req: &StageRunRequest, err: &str) -> StageRunOutcome {
        StageRunOutcome {
            harness_error: Some(err.to_owned()),
            applied: Some(honest(req)),
            ..Default::default()
        }
    }

    /// Fails every request with `sig` and a per-stage stable hash.
    fn consistent(req: &StageRunRequest, sig: &str) -> StageRunOutcome {
        fail_outcome(req, sig, &format!("fail-stage-{}", req.stage), None)
    }

    struct InconclusiveParts {
        reason: String,
        missing_boundaries: Vec<String>,
        ablated: Vec<FlakeAxis>,
        invalid: Vec<AxisIssue>,
        different: Vec<AxisIssue>,
        skipped: Vec<AxisIssue>,
    }

    impl InconclusiveParts {
        fn invalid_axes(&self) -> Vec<FlakeAxis> {
            self.invalid.iter().map(|i| i.axis).collect()
        }
        fn invalid_reason(&self, axis: FlakeAxis) -> String {
            self.invalid
                .iter()
                .find(|i| i.axis == axis)
                .map(|i| i.reason.clone())
                .unwrap_or_else(|| panic!("{axis:?} not in invalid axes {:?}", self.invalid))
        }
    }

    fn inconclusive(v: FlakeVsConsistentVerdict) -> InconclusiveParts {
        match v {
            FlakeVsConsistentVerdict::Inconclusive {
                reason,
                missing_boundaries,
                ablated_axes,
                invalid_axes,
                different_failure_axes,
                skipped_axes,
            } => InconclusiveParts {
                reason,
                missing_boundaries,
                ablated: ablated_axes,
                invalid: invalid_axes,
                different: different_failure_axes,
                skipped: skipped_axes,
            },
            other => panic!("expected Inconclusive, got {other:?}"),
        }
    }

    #[test]
    fn stage1_non_repro_and_harness_error_inconclusive() {
        let cap = sample_capsule();
        let engine = CapsuleV2VerdictEngine::default();

        let mut exec_pass = FnExecutor(|req: &StageRunRequest| {
            Ok(StageRunOutcome {
                missing_boundaries: vec!["unmanaged-thread".to_owned()],
                ..pass_outcome(req, "pass-s1")
            })
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_pass).unwrap());
        assert!(v.reason.contains("passed"));
        assert_eq!(v.missing_boundaries, vec!["unmanaged-thread"]);

        let mut exec_err = FnExecutor(|req: &StageRunRequest| {
            Ok(StageRunOutcome {
                missing_boundaries: vec!["agent-init".to_owned()],
                ..harness_outcome(req, "agent crashed")
            })
        });
        let v2 = inconclusive(engine.evaluate(&cap, &mut exec_err).unwrap());
        assert!(v2.reason.contains("agent crashed"));
        assert_eq!(v2.missing_boundaries, vec!["agent-init"]);
    }

    // Defect 1 (old: `unwrap_or_else(|| capsule.failure_signature())`): a
    // replay that reports no signature used to adopt the anchor's and, with
    // stage 7 also unsigned, ended as ProvenConsistentBug.
    #[test]
    fn stage1_missing_signature_never_substitutes_anchor() {
        let cap = sample_capsule();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            Ok(StageRunOutcome {
                failure_signature: None,
                ..consistent(req, "")
            })
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert!(
            v.reason.contains("without a failure signature")
                && v.reason.contains("not substituted"),
            "{}",
            v.reason
        );
    }

    // Defect 1 (old: reported signature never compared with the anchor): any
    // failure counted as the capsule's failure.
    #[test]
    fn stage1_signature_must_match_capsule_anchor() {
        let cap = sample_capsule();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec =
            FnExecutor(|req: &StageRunRequest| Ok(consistent(req, "IllegalStateException:other")));
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert!(
            v.reason.contains("'IllegalStateException:other'")
                && v.reason.contains("differs from the capsule anchor"),
            "{}",
            v.reason
        );
    }

    #[test]
    fn stage1_unstable_baseline_hash_is_inconclusive() {
        let cap = sample_capsule();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut calls = 0u32;
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            calls += 1;
            Ok(fail_outcome(req, &sig, &format!("fail-run-{calls}"), None))
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert!(
            v.reason.contains("not replay-stable")
                && v.reason.contains("'fail-run-2'")
                && v.reason.contains("'fail-run-1'"),
            "{}",
            v.reason
        );
    }

    #[test]
    fn stage2_test_order_pollution_bisects_exact_polluter() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests = vec![
            "Test1".to_owned(),
            "Test2".to_owned(),
            "Test3_Polluter".to_owned(),
            "Test4".to_owned(),
            "Test5".to_owned(),
        ];
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();

        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.worker_prefix_tests.iter().any(|t| t == "Test3_Polluter") {
                Ok(fail_outcome(
                    req,
                    &sig,
                    "fail-polluted",
                    Some("SharedState.java:18"),
                ))
            } else {
                Ok(pass_outcome(req, "pass-isolated"))
            }
        });

        let verdict = engine.evaluate(&cap, &mut exec).unwrap();
        match verdict {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                pass_twin_hash,
                fail_twin_hash,
                threshold_ms,
                polluter,
                culprit_loc,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::TestOrderPollution);
                assert_eq!(pass_twin_hash, "pass-isolated");
                assert_eq!(fail_twin_hash, "fail-polluted");
                assert_eq!(threshold_ms, None);
                assert_eq!(polluter, Some("Test3_Polluter".to_owned()));
                assert_eq!(culprit_loc, Some("SharedState.java:18".to_owned()));
            }
            other => panic!("expected TestOrderPollution, got {other:?}"),
        }
    }

    #[test]
    fn stage2_brittle_test_with_candidate_setters() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let engine = CapsuleV2VerdictEngine::new(VerdictEngineConfig {
            candidate_setters: vec!["TestWrong".to_owned(), "TestInitFixture".to_owned()],
            ..Default::default()
        });
        let sig = cap.failure_signature();

        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.worker_prefix_tests.iter().any(|t| t == "TestInitFixture") {
                Ok(pass_outcome(req, "pass-with-setter"))
            } else {
                Ok(fail_outcome(
                    req,
                    &sig,
                    "fail-isolated",
                    Some("BrittleTest.java:12"),
                ))
            }
        });

        let verdict = engine.evaluate(&cap, &mut exec).unwrap();
        match verdict {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                pass_twin_hash,
                fail_twin_hash,
                polluter,
                culprit_loc,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::BrittleTest);
                assert_eq!(pass_twin_hash, "pass-with-setter");
                assert_eq!(fail_twin_hash, "fail-isolated");
                assert_eq!(polluter, Some("TestInitFixture".to_owned()));
                assert_eq!(culprit_loc, Some("BrittleTest.java:12".to_owned()));
            }
            other => panic!("expected BrittleTest, got {other:?}"),
        }
    }

    #[test]
    fn stage3_hash_rng_and_statistical_hypothesis() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let engine = CapsuleV2VerdictEngine::default();

        // 1. CollectionHashOrder
        let sig = cap.failure_signature();
        let mut exec_hash = FnExecutor(|req: &StageRunRequest| {
            if req.salt32l != Some(42) {
                Ok(pass_outcome(req, "pass-hash"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-hash", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_hash).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake { axis, .. } => {
                assert_eq!(axis, FlakeAxis::CollectionHashOrder)
            }
            other => panic!("expected CollectionHashOrder, got {other:?}"),
        }

        // 2. UnseededRandomness
        let baseline_seed = cap.entropy_header.master_entropy_seed;
        let mut exec_rng = FnExecutor(|req: &StageRunRequest| {
            if req.rng_seed != baseline_seed {
                Ok(pass_outcome(req, "pass-rng"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-rng", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_rng).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake { axis, .. } => {
                assert_eq!(axis, FlakeAxis::UnseededRandomness)
            }
            other => panic!("expected UnseededRandomness, got {other:?}"),
        }

        // 3. StatisticalHypothesis
        cap.failure_anchor.message = "chi-square p-value 0.008 < alpha 0.01".to_owned();
        let stat_sig = cap.failure_signature();
        let mut exec_stat = FnExecutor(|req: &StageRunRequest| {
            if req.rng_seed != baseline_seed {
                Ok(pass_outcome(req, "pass-stat"))
            } else {
                Ok(fail_outcome(req, &stat_sig, "fail-stat", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_stat).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake { axis, .. } => {
                assert_eq!(axis, FlakeAxis::StatisticalHypothesis)
            }
            other => panic!("expected StatisticalHypothesis, got {other:?}"),
        }
    }

    #[test]
    fn stage4_timezone_and_binary_searched_deadline_threshold() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let engine = CapsuleV2VerdictEngine::default();

        // 1. Timezone flip
        let sig = cap.failure_signature();
        let mut exec_tz = FnExecutor(|req: &StageRunRequest| {
            if req.timezone != "UTC" {
                Ok(pass_outcome(req, "pass-tz"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-tz", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_tz).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis, threshold_ms, ..
            } => {
                assert_eq!(axis, FlakeAxis::TimeOrDeadlineMargin);
                assert_eq!(threshold_ms, None);
            }
            other => panic!("expected TimeOrDeadlineMargin, got {other:?}"),
        }

        // 2. Inverted deadline margin: fails when delay < 350, passes when delay >= 350
        let mut exec_inv_delay = FnExecutor(|req: &StageRunRequest| {
            if req.queue_delay_ms >= 350 {
                Ok(pass_outcome(req, "pass-delay-350"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-delay-0", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_inv_delay).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                threshold_ms,
                pass_twin_hash,
                fail_twin_hash,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::TimeOrDeadlineMargin);
                assert_eq!(threshold_ms, Some(350));
                assert_eq!(pass_twin_hash, "pass-delay-350");
                assert_eq!(fail_twin_hash, "fail-delay-0");
            }
            other => panic!("expected TimeOrDeadlineMargin(350), got {other:?}"),
        }

        // 3. Former "normal" deadline margin (0ms passes, 350ms+ fails). The
        // old test proved a 350ms threshold from an executor keyed on the
        // stage number: the stage-4 delay=0 request is knob-for-knob the
        // failing stage-1 baseline, so its "pass" contradicted the baseline
        // and no perturbation was engaged. The baseline is now the lower
        // bracket and this scenario must not yield a threshold.
        let base_tz = cap.entropy_header.timezone.clone();
        let base_epoch = cap.entropy_header.virtual_clock_epoch_ns;
        let mut exec_norm_delay = FnExecutor(|req: &StageRunRequest| {
            if req.stage == 1 {
                return Ok(fail_outcome(req, &sig, "fail-s1", None));
            }
            if req.stage == 4
                && req.timezone == base_tz
                && req.virtual_clock_epoch_ns == base_epoch
                && req.queue_delay_ms < 350
            {
                Ok(pass_outcome(req, "pass-under-350"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-over-350", None))
            }
        });
        let v = engine.evaluate(&cap, &mut exec_norm_delay).unwrap();
        assert!(
            !matches!(v, FlakeVsConsistentVerdict::ProvenFlake { .. }),
            "stage-number-keyed executor must not prove a deadline flake: {v:?}"
        );
    }

    // Defect 4: a harness-error midpoint used to move the bracket and yield a
    // fabricated threshold_ms. Old inverted bisection: lo=1, hi=2000, every
    // midpoint "not a valid pass" -> lo climbs to 2000 -> threshold 2000.
    #[test]
    fn deadline_harness_error_midpoint_aborts_bisection() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let max = engine.config.deadline_max_ms;
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.queue_delay_ms > 0 && req.queue_delay_ms < max {
                Ok(harness_outcome(req, "worker OOM at midpoint"))
            } else if req.queue_delay_ms >= max {
                Ok(pass_outcome(req, "pass-delay-max"))
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        let reason = v.invalid_reason(FlakeAxis::TimeOrDeadlineMargin);
        assert!(
            reason.contains("deadline bisection aborted")
                && reason.contains("queue_delay_ms=1000")
                && reason.contains("worker OOM at midpoint"),
            "{reason}"
        );
        assert!(!v.ablated.contains(&FlakeAxis::TimeOrDeadlineMargin));
        assert!(v.reason.contains("not cleanly ablated"), "{}", v.reason);

        // A different-signature midpoint aborts too (only matching failures
        // move the lower bracket).
        let mut exec_diff = FnExecutor(|req: &StageRunRequest| {
            if req.queue_delay_ms > 0 && req.queue_delay_ms < max {
                Ok(fail_outcome(req, "OtherError", "fail-other", None))
            } else if req.queue_delay_ms >= max {
                Ok(pass_outcome(req, "pass-delay-max"))
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_diff).unwrap());
        assert!(v
            .invalid_reason(FlakeAxis::TimeOrDeadlineMargin)
            .contains("different failure"));
    }

    #[test]
    fn stage5_schedule_race_and_jmm_memory_visibility() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let engine = CapsuleV2VerdictEngine::default();

        // 1. ThreadOrAsyncScheduleRace
        let sig = cap.failure_signature();
        let mut exec_sched = FnExecutor(|req: &StageRunRequest| {
            if req.schedule_seed == 3 {
                Ok(pass_outcome(req, "pass-sched-3"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-sched-0", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_sched).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                pass_twin_hash,
                fail_twin_hash,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::ThreadOrAsyncScheduleRace);
                assert_ne!(pass_twin_hash, fail_twin_hash);
                assert_eq!(pass_twin_hash, "pass-sched-3");
                assert_eq!(fail_twin_hash, "fail-sched-0");
            }
            other => panic!("expected ThreadOrAsyncScheduleRace, got {other:?}"),
        }

        // 2. JmmMemoryVisibility
        let mut exec_jmm = FnExecutor(|req: &StageRunRequest| {
            if req.stale_reads {
                Ok(pass_outcome(req, "pass-stale-read"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-fresh-read", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_jmm).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                pass_twin_hash,
                fail_twin_hash,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::JmmMemoryVisibility);
                assert_eq!(pass_twin_hash, "pass-stale-read");
                assert_eq!(fail_twin_hash, "fail-fresh-read");
            }
            other => panic!("expected JmmMemoryVisibility, got {other:?}"),
        }
    }

    #[test]
    fn stage6_external_wire_ablation() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let engine = CapsuleV2VerdictEngine::default();

        let sig = cap.failure_signature();
        let mut exec_wire = FnExecutor(|req: &StageRunRequest| {
            if !req.replay_wire_frames {
                Ok(pass_outcome(req, "pass-no-wire"))
            } else {
                Ok(fail_outcome(req, &sig, "fail-wire-503", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_wire).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                pass_twin_hash,
                fail_twin_hash,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::ExternalIoOrNetworkFault);
                assert_eq!(pass_twin_hash, "pass-no-wire");
                assert_eq!(fail_twin_hash, "fail-wire-503");
            }
            other => panic!("expected ExternalIoOrNetworkFault, got {other:?}"),
        }
    }

    #[test]
    fn stage7_consistent_bug_and_instrumentation_discrepancy() {
        let cap = sample_capsule();
        let engine = CapsuleV2VerdictEngine::default();

        let sig = cap.failure_signature();

        // 1. Fails identically across all 7 stages + uninstrumented -> ProvenConsistentBug
        let mut exec_consistent = FnExecutor(|req: &StageRunRequest| {
            Ok(fail_outcome(
                req,
                &sig,
                &format!("fail-stage-{}", req.stage),
                Some("OrderService.java:77"),
            ))
        });
        match engine.evaluate(&cap, &mut exec_consistent).unwrap() {
            FlakeVsConsistentVerdict::ProvenConsistentBug {
                signature,
                ablated_axes,
                culprit_loc,
                skipped_axes,
            } => {
                assert_eq!(signature, sig);
                assert_eq!(culprit_loc, Some("OrderService.java:77".to_owned()));
                let skipped: Vec<FlakeAxis> = skipped_axes.iter().map(|s| s.axis).collect();
                assert_eq!(skipped, vec![FlakeAxis::BrittleTest]);
                assert!(!ablated_axes.contains(&FlakeAxis::BrittleTest));
                assert!(ablated_axes.contains(&FlakeAxis::TestOrderPollution));
                assert!(ablated_axes.contains(&FlakeAxis::CollectionHashOrder));
                assert!(ablated_axes.contains(&FlakeAxis::UnseededRandomness));
                assert!(ablated_axes.contains(&FlakeAxis::TimeOrDeadlineMargin));
                assert!(ablated_axes.contains(&FlakeAxis::ThreadOrAsyncScheduleRace));
                assert!(ablated_axes.contains(&FlakeAxis::JmmMemoryVisibility));
                assert!(ablated_axes.contains(&FlakeAxis::ExternalIoOrNetworkFault));
            }
            other => panic!("expected ProvenConsistentBug, got {other:?}"),
        }

        // 2. Stage 7 uninstrumented passes -> Inconclusive
        let mut exec_inst_only = FnExecutor(|req: &StageRunRequest| {
            if req.uninstrumented {
                Ok(StageRunOutcome {
                    missing_boundaries: vec!["agent-bytecode-hook".to_owned()],
                    ..pass_outcome(req, "pass-uninst")
                })
            } else {
                Ok(fail_outcome(req, &sig, "fail-inst", None))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_inst_only).unwrap());
        assert!(v.reason.contains("uninstrumented"));
        assert_eq!(v.missing_boundaries, vec!["agent-bytecode-hook"]);

        // 2b. Clean stage-7 pass -> Inconclusive
        let mut exec_inst_pass = FnExecutor(|req: &StageRunRequest| {
            if req.uninstrumented {
                Ok(pass_outcome(req, ""))
            } else {
                Ok(fail_outcome(req, &sig, "fail-inst", None))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_inst_pass).unwrap());
        assert!(v.reason.contains("passed while instrumented replay failed"));

        // 3. Stage 7 signature mismatch -> Inconclusive
        let mut exec_mismatch = FnExecutor(|req: &StageRunRequest| {
            if req.uninstrumented {
                Ok(fail_outcome(req, "DifferentException", "fail-diff", None))
            } else {
                Ok(fail_outcome(req, &sig, "fail-base", None))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_mismatch).unwrap());
        assert!(
            v.reason.contains("stage 7") && v.reason.contains("differs"),
            "{}",
            v.reason
        );
    }

    // Defect 6: stage 7 used to accept an absent signature
    // (`if let Some(ref sig7)`) and ignore missing boundaries, so both of
    // these ended as ProvenConsistentBug.
    #[test]
    fn stage7_requires_signature_boundaries_and_reproducibility() {
        let cap = sample_capsule();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();

        let mut exec_unsigned = FnExecutor(|req: &StageRunRequest| {
            let mut out = consistent(req, &sig);
            if req.uninstrumented {
                out.failure_signature = None;
            }
            Ok(out)
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_unsigned).unwrap());
        assert!(
            v.reason.contains("stage 7") && v.reason.contains("failure without a signature"),
            "{}",
            v.reason
        );

        let mut exec_boundary = FnExecutor(|req: &StageRunRequest| {
            let mut out = consistent(req, &sig);
            if req.uninstrumented {
                out.missing_boundaries = vec!["native-thread".to_owned()];
            }
            Ok(out)
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_boundary).unwrap());
        assert!(
            v.reason.contains("stage 7") && v.reason.contains("missing boundaries"),
            "{}",
            v.reason
        );
        assert_eq!(v.missing_boundaries, vec!["native-thread"]);

        let mut stage7_calls = 0u32;
        let mut exec_unstable = FnExecutor(|req: &StageRunRequest| {
            if req.uninstrumented {
                stage7_calls += 1;
                return Ok(fail_outcome(req, &sig, &format!("s7-{stage7_calls}"), None));
            }
            Ok(consistent(req, &sig))
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_unstable).unwrap());
        assert!(v.reason.contains("not reproducible"), "{}", v.reason);
    }

    // Defect 2: one isolated pass used to be a proof.
    #[test]
    fn single_unconfirmed_pass_is_not_a_proof() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut passes_left = 1u32;
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.salt32l != Some(42) && passes_left > 0 {
                passes_left -= 1;
                return Ok(pass_outcome(req, "pass-once"));
            }
            Ok(consistent(req, &sig))
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert_eq!(v.invalid_axes(), vec![FlakeAxis::CollectionHashOrder]);
        let reason = v.invalid_reason(FlakeAxis::CollectionHashOrder);
        assert!(
            reason.contains("unconfirmed pass") && reason.contains("matching failure"),
            "{reason}"
        );
        assert!(v.reason.contains("CollectionHashOrder"), "{}", v.reason);

        // Confirmation passes but with another hash: pass twin not stable.
        let mut n = 0u32;
        let mut exec_unstable = FnExecutor(|req: &StageRunRequest| {
            if req.salt32l != Some(42) {
                n += 1;
                return Ok(pass_outcome(req, &format!("pass-{n}")));
            }
            Ok(consistent(req, &sig))
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_unstable).unwrap());
        assert!(v
            .invalid_reason(FlakeAxis::CollectionHashOrder)
            .contains("pass twin not replay-stable"));
    }

    // Defect 2: the pass twin's hash was never compared with the fail twin's.
    #[test]
    fn pass_twin_hash_equal_to_fail_twin_is_rejected() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.schedule_seed == 3 {
                Ok(pass_outcome(req, "same-hash"))
            } else {
                Ok(fail_outcome(req, &sig, "same-hash", None))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert_eq!(v.invalid_axes(), vec![FlakeAxis::ThreadOrAsyncScheduleRace]);
        assert!(v
            .invalid_reason(FlakeAxis::ThreadOrAsyncScheduleRace)
            .contains("equals the fail twin hash"));
    }

    // Defects 2 and 3: missing boundaries on a passing twin were ignored.
    #[test]
    fn pass_with_missing_boundaries_is_invalid() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.stale_reads {
                Ok(StageRunOutcome {
                    missing_boundaries: vec!["unmanaged-thread".to_owned()],
                    ..pass_outcome(req, "pass-stale")
                })
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert_eq!(v.invalid_axes(), vec![FlakeAxis::JmmMemoryVisibility]);
        assert!(v
            .invalid_reason(FlakeAxis::JmmMemoryVisibility)
            .contains("missing boundaries [\"unmanaged-thread\"]"));
    }

    // Defect 2: engagement of the perturbation was assumed, not measured.
    #[test]
    fn pass_without_engagement_receipt_is_invalid() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let sig = cap.failure_signature();
        let baseline_seed = cap.entropy_header.master_entropy_seed;
        let engine = CapsuleV2VerdictEngine::default();

        // No receipt at all.
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.rng_seed != baseline_seed {
                Ok(StageRunOutcome {
                    applied: None,
                    ..pass_outcome(req, "pass-rng")
                })
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert_eq!(v.invalid_axes(), vec![FlakeAxis::UnseededRandomness]);
        assert!(v
            .invalid_reason(FlakeAxis::UnseededRandomness)
            .contains("axis not engaged: no engagement receipt for changed rng_seed"));

        // Receipt shows the worker kept the baseline seed.
        let mut exec_ignored = FnExecutor(|req: &StageRunRequest| {
            if req.rng_seed != baseline_seed {
                let mut out = pass_outcome(req, "pass-rng");
                out.applied.as_mut().unwrap().rng_seed = Some(baseline_seed);
                Ok(out)
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_ignored).unwrap());
        assert!(v
            .invalid_reason(FlakeAxis::UnseededRandomness)
            .contains(&format!("receipt shows rng_seed={baseline_seed}")));

        // Receipt omits the changed knob.
        let mut exec_silent = FnExecutor(|req: &StageRunRequest| {
            if req.rng_seed != baseline_seed {
                let mut out = pass_outcome(req, "pass-rng");
                out.applied.as_mut().unwrap().rng_seed = None;
                Ok(out)
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec_silent).unwrap());
        assert!(v
            .invalid_reason(FlakeAxis::UnseededRandomness)
            .contains("receipt does not show the requested rng_seed"));
    }

    // Defect 5: an axis whose every probe was a harness error used to be
    // listed as ablated in a ProvenConsistentBug.
    #[test]
    fn all_harness_error_axis_is_invalid_and_blocks_consistent_verdict() {
        let cap = sample_capsule();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.schedule_seed != 0 {
                Ok(harness_outcome(req, "scheduler crashed"))
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert_eq!(v.invalid_axes(), vec![FlakeAxis::ThreadOrAsyncScheduleRace]);
        assert!(!v.ablated.contains(&FlakeAxis::ThreadOrAsyncScheduleRace));
        assert!(v.ablated.contains(&FlakeAxis::JmmMemoryVisibility));
        assert!(
            v.reason.contains("ThreadOrAsyncScheduleRace invalid")
                && v.reason.contains("harness error: scheduler crashed"),
            "{}",
            v.reason
        );
    }

    // Defect 3: a probe failing with a different signature was counted as
    // ablation of the axis.
    #[test]
    fn different_signature_on_axis_blocks_consistent_verdict() {
        let cap = sample_capsule();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.timezone != "UTC" {
                Ok(fail_outcome(req, "DateTimeException:tz", "fail-tz", None))
            } else {
                Ok(consistent(req, &sig))
            }
        });
        let v = inconclusive(engine.evaluate(&cap, &mut exec).unwrap());
        assert!(v.invalid.is_empty(), "{:?}", v.invalid);
        let different: Vec<FlakeAxis> = v.different.iter().map(|d| d.axis).collect();
        assert_eq!(different, vec![FlakeAxis::TimeOrDeadlineMargin]);
        assert!(v.different[0].reason.contains("'DateTimeException:tz'"));
        assert!(!v.ablated.contains(&FlakeAxis::TimeOrDeadlineMargin));
        assert!(
            v.reason.contains("TimeOrDeadlineMargin different failure"),
            "{}",
            v.reason
        );
    }

    // Defect 7: harness errors counted as "not failing", so an invalid left
    // half followed by a passing right half named the whole prefix
    // "A,B,C,D" as a combined polluter.
    #[test]
    fn polluter_bisection_with_invalid_half_names_nobody() {
        let mut cap = sample_capsule();
        let prefix: Vec<String> = ["A", "B", "C", "D"].map(str::to_owned).to_vec();
        cap.env_file_table.worker_prefix_tests = prefix.clone();
        let sig = cap.failure_signature();
        let engine = CapsuleV2VerdictEngine::default();
        let mut exec = FnExecutor(|req: &StageRunRequest| {
            let p = &req.worker_prefix_tests;
            if *p == ["A", "B"] {
                Ok(harness_outcome(req, "fork died"))
            } else if p.iter().any(|t| t == "B") {
                Ok(fail_outcome(req, &sig, "fail-polluted", None))
            } else {
                Ok(pass_outcome(req, "pass-clean"))
            }
        });
        match engine.evaluate(&cap, &mut exec).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis,
                polluter,
                evidence,
                ..
            } => {
                assert_eq!(axis, FlakeAxis::TestOrderPollution);
                assert_eq!(polluter, None);
                assert!(
                    evidence.contains("aborted, no polluter named")
                        && evidence.contains("harness error: fork died"),
                    "{evidence}"
                );
            }
            other => panic!("expected TestOrderPollution without polluter, got {other:?}"),
        }
    }

    #[test]
    fn classify_probe_four_way_and_serde_compat() {
        let cap = sample_capsule();
        let base = baseline_request(&cap);
        let sig = cap.failure_signature();
        let classify = |o: &StageRunOutcome| classify_probe(o, &base, &base, &sig, true);
        assert_eq!(
            classify(&fail_outcome(&base, &sig, "h", None)),
            ProbeClass::MatchingFailure
        );
        assert_eq!(
            classify(&fail_outcome(&base, "X", "h", None)),
            ProbeClass::DifferentFailure {
                signature: "X".to_owned()
            }
        );
        assert_eq!(classify(&pass_outcome(&base, "h")), ProbeClass::VerifiedPass);
        assert!(matches!(
            classify(&pass_outcome(&base, "")),
            ProbeClass::Invalid { reason } if reason == "empty event_hash"
        ));
        assert!(matches!(
            classify(&fail_outcome(&base, "  ", "h", None)),
            ProbeClass::Invalid { reason } if reason == "failure without a signature"
        ));

        // Pre-receipt JSON still deserializes; receipt fields are camelCase.
        let old: StageRunOutcome = serde_json::from_str(
            r#"{"passed":false,"failureSignature":"s","eventHash":"h","culpritLoc":null,"missingBoundaries":[]}"#,
        )
        .unwrap();
        assert_eq!(old.applied, None);
        let receipt: AppliedKnobs =
            serde_json::from_str(r#"{"rngSeed":7,"pythonHashSeed":3}"#).unwrap();
        assert_eq!(receipt.rng_seed, Some(7));
        assert_eq!(receipt.python_hash_seed, Some(3));
        let old_verdict: FlakeVsConsistentVerdict = serde_json::from_str(
            r#"{"verdict":"inconclusive","reason":"r","missing_boundaries":[]}"#,
        )
        .unwrap();
        assert!(matches!(
            old_verdict,
            FlakeVsConsistentVerdict::Inconclusive { invalid_axes, .. } if invalid_axes.is_empty()
        ));
    }
}
