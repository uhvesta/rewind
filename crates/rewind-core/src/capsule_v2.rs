use crate::prng::SplitMix64;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const CAPSULE_V2_MAGIC: &[u8; 8] = b"RWCAP002";
pub const CAPSULE_V2_VERSION: u32 = 2;
pub const CAPSULE_V2_SCHEMA_VERSION: &str = "rewind-capsule/v2";

const SLAB_COUNT: u32 = 5;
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
}

impl CapsuleV2 {
    pub fn encode_binary(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(CAPSULE_V2_MAGIC);
        out.extend_from_slice(&CAPSULE_V2_VERSION.to_le_bytes());
        out.extend_from_slice(&SLAB_COUNT.to_le_bytes());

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
        if slab_count != SLAB_COUNT {
            bail!("invalid capsule-v2 slab count: {slab_count} (expected {SLAB_COUNT})");
        }

        let body_len = bytes.len() - FOOTER_LEN;
        let body = &bytes[..body_len];
        let footer = &bytes[body_len..];
        let computed_digest: [u8; 32] = Sha256::digest(body).into();
        if computed_digest.as_slice() != footer {
            bail!("capsule-v2 SHA-256 footer mismatch");
        }

        let mut reader = BinaryReader::new(&body[HEADER_LEN..]);
        let mut seen = [false; SLAB_COUNT as usize];

        let mut sync_ring = None;
        let mut entropy_and_clocks = None;
        let mut wire_frames = None;
        let mut env_file_table = None;
        let mut failure_anchor = None;

        for _ in 0..SLAB_COUNT {
            let tag = reader.read_u8()?;
            let payload_len = reader.read_u32()? as usize;
            let payload = reader.read_bytes(payload_len)?;

            let idx = match tag {
                1..=5 => (tag - 1) as usize,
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

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageRunOutcome {
    pub passed: bool,
    pub failure_signature: Option<String>,
    pub event_hash: String,
    pub culprit_loc: Option<String>,
    pub polluter: Option<String>,
    pub missing_boundaries: Vec<String>,
    pub harness_error: Option<String>,
}

pub trait StageExecutor {
    fn execute(&mut self, req: &StageRunRequest) -> Result<StageRunOutcome>;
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
        ablated_axes: Vec<FlakeAxis>,
        culprit_loc: Option<String>,
    },
    Inconclusive {
        reason: String,
        missing_boundaries: Vec<String>,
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
        let baseline_req = baseline_request(capsule);
        let mut ablated_axes: Vec<FlakeAxis> = Vec::new();

        // Stage 1: Exact Capsule Replay
        let s1 = executor.execute(&baseline_req)?;
        if let Some(err) = s1.harness_error {
            return Ok(FlakeVsConsistentVerdict::Inconclusive {
                reason: format!("stage 1 exact capsule replay harness error: {err}"),
                missing_boundaries: s1.missing_boundaries,
            });
        }
        if s1.passed {
            return Ok(FlakeVsConsistentVerdict::Inconclusive {
                reason: "stage 1 exact capsule replay passed (failure not reproduced)".to_owned(),
                missing_boundaries: s1.missing_boundaries,
            });
        }
        let fail_twin_hash = s1.event_hash;
        let baseline_sig = s1
            .failure_signature
            .unwrap_or_else(|| capsule.failure_signature());
        let baseline_culprit = s1.culprit_loc;

        // Stage 2: Order / State-Pollution Ablation
        if !capsule.env_file_table.worker_prefix_tests.is_empty() {
            let mut req = baseline_req.clone();
            req.stage = 2;
            req.worker_prefix_tests.clear();
            let isolated = executor.execute(&req)?;
            if is_valid_pass(&isolated) {
                let pinpointed = bisect_polluter(
                    &baseline_req,
                    &capsule.env_file_table.worker_prefix_tests,
                    executor,
                )?;
                let polluter = isolated.polluter.or(pinpointed);
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::TestOrderPollution,
                    evidence: format!(
                        "isolated execution without prefix {:?} passed; pinpointed polluter {:?}",
                        capsule.env_file_table.worker_prefix_tests, polluter
                    ),
                    pass_twin_hash: isolated.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter,
                    culprit_loc: isolated.culprit_loc.or(baseline_culprit),
                });
            }
            push_axis(&mut ablated_axes, FlakeAxis::TestOrderPollution);
        } else {
            push_axis(&mut ablated_axes, FlakeAxis::TestOrderPollution);
            if !self.config.candidate_setters.is_empty() {
                for setter in &self.config.candidate_setters {
                    let mut req = baseline_req.clone();
                    req.stage = 2;
                    req.worker_prefix_tests = vec![setter.clone()];
                    let outcome = executor.execute(&req)?;
                    if is_valid_pass(&outcome) {
                        let polluter = outcome.polluter.or_else(|| Some(setter.clone()));
                        return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                            axis: FlakeAxis::BrittleTest,
                            evidence: format!(
                                "prefixing candidate state setter '{setter}' flipped failing isolated test to pass"
                            ),
                            pass_twin_hash: outcome.event_hash,
                            fail_twin_hash,
                            threshold_ms: None,
                            polluter,
                            culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                        });
                    }
                }
                push_axis(&mut ablated_axes, FlakeAxis::BrittleTest);
            }
        }

        // Stage 3: Hash / RNG / Statistical Ablation
        let mut rng =
            SplitMix64::new(capsule.entropy_header.master_entropy_seed ^ STAGE3_RNG_SALT);
        let hash_probes = self.config.hash_rng_probes.max(1);
        for _ in 0..hash_probes {
            let mut new_salt = rng.next_u64() as i64;
            if Some(new_salt) == baseline_req.salt32l {
                new_salt = new_salt.wrapping_add(1);
            }
            let mut new_py_hash = ((rng.next_u64() % 4_294_967_295) + 1) as u32;
            if Some(new_py_hash) == baseline_req.python_hash_seed {
                new_py_hash = (new_py_hash % 4_294_967_295) + 1;
            }
            let mut req = baseline_req.clone();
            req.stage = 3;
            req.salt32l = Some(new_salt);
            req.python_hash_seed = Some(new_py_hash);
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::CollectionHashOrder,
                    evidence: format!(
                        "perturbing hash seed (salt32l={new_salt}, python_hash_seed={new_py_hash}) with fixed rng_seed flipped failure to pass"
                    ),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
        }
        push_axis(&mut ablated_axes, FlakeAxis::CollectionHashOrder);

        let rng_probes = self.config.hash_rng_probes.max(1);
        let statistical = looks_statistical(&baseline_sig, &capsule.failure_anchor.message);
        for _ in 0..rng_probes {
            let mut new_rng_seed = rng.next_u64();
            if new_rng_seed == baseline_req.rng_seed {
                new_rng_seed = new_rng_seed.wrapping_add(1);
            }
            let mut req = baseline_req.clone();
            req.stage = 3;
            req.rng_seed = new_rng_seed;
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                let axis = if statistical {
                    FlakeAxis::StatisticalHypothesis
                } else {
                    FlakeAxis::UnseededRandomness
                };
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis,
                    evidence: format!(
                        "perturbing rng_seed to {new_rng_seed} (hash seeds fixed) flipped failure to pass"
                    ),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
        }
        push_axis(
            &mut ablated_axes,
            if statistical {
                FlakeAxis::StatisticalHypothesis
            } else {
                FlakeAxis::UnseededRandomness
            },
        );

        // Stage 4: Clock / Timezone / Deadline Ablation
        for tz in ["UTC", "America/Los_Angeles", "Asia/Kolkata"] {
            if tz == baseline_req.timezone {
                continue;
            }
            let mut req = baseline_req.clone();
            req.stage = 4;
            req.timezone = tz.to_owned();
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::TimeOrDeadlineMargin,
                    evidence: format!(
                        "timezone ablation from '{}' to '{tz}' flipped failure to pass",
                        baseline_req.timezone
                    ),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
        }

        // +86_400s and US spring-forward DST jump boundary (2024-03-10T10:00:00Z)
        let candidate_epochs = [
            baseline_req
                .virtual_clock_epoch_ns
                .saturating_add(86_400_i64 * 1_000_000_000),
            1_710_064_800_000_000_000_i64,
        ];
        for epoch_ns in candidate_epochs {
            if epoch_ns == baseline_req.virtual_clock_epoch_ns {
                continue;
            }
            let mut req = baseline_req.clone();
            req.stage = 4;
            req.virtual_clock_epoch_ns = epoch_ns;
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::TimeOrDeadlineMargin,
                    evidence: format!(
                        "virtual clock epoch ablation from {} to {epoch_ns} flipped failure to pass",
                        baseline_req.virtual_clock_epoch_ns
                    ),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
        }

        if self.config.deadline_max_ms > 0 {
            let mut req0 = baseline_req.clone();
            req0.stage = 4;
            req0.queue_delay_ms = 0;
            let d0 = executor.execute(&req0)?;

            let mut req_max = baseline_req.clone();
            req_max.stage = 4;
            req_max.queue_delay_ms = self.config.deadline_max_ms;
            let dmax = executor.execute(&req_max)?;

            let d0_pass = is_valid_pass(&d0);
            let dmax_pass = is_valid_pass(&dmax);

            if d0_pass && is_valid_fail(&dmax) {
                // Normal deadline sensitivity: small delays pass, large delays fail.
                let mut lo = 1u64;
                let mut hi = self.config.deadline_max_ms;
                let mut best_pass = d0;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let mut req = baseline_req.clone();
                    req.stage = 4;
                    req.queue_delay_ms = mid;
                    let o = executor.execute(&req)?;
                    if is_valid_pass(&o) {
                        best_pass = o;
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::TimeOrDeadlineMargin,
                    evidence: format!(
                        "queue delay deadline threshold detected at tau_star={lo}ms (0ms passes, {}ms fails)",
                        self.config.deadline_max_ms
                    ),
                    pass_twin_hash: best_pass.event_hash,
                    fail_twin_hash,
                    threshold_ms: Some(lo),
                    polluter: None,
                    culprit_loc: best_pass.culprit_loc.or(baseline_culprit),
                });
            } else if is_valid_fail(&d0) && dmax_pass {
                // Inverted deadline margin: 0ms fails, larger delays pass.
                let mut lo = 1u64;
                let mut hi = self.config.deadline_max_ms;
                let mut best_pass = dmax;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let mut req = baseline_req.clone();
                    req.stage = 4;
                    req.queue_delay_ms = mid;
                    let o = executor.execute(&req)?;
                    if is_valid_pass(&o) {
                        best_pass = o;
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::TimeOrDeadlineMargin,
                    evidence: format!(
                        "inverted queue delay margin detected at tau_star={lo}ms (0ms fails, {}ms passes)",
                        self.config.deadline_max_ms
                    ),
                    pass_twin_hash: best_pass.event_hash,
                    fail_twin_hash,
                    threshold_ms: Some(lo),
                    polluter: None,
                    culprit_loc: best_pass.culprit_loc.or(baseline_culprit),
                });
            } else if d0_pass {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::TimeOrDeadlineMargin,
                    evidence: "queue_delay_ms=0 passed across entire deadline window".to_owned(),
                    pass_twin_hash: d0.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: d0.culprit_loc.or(baseline_culprit),
                });
            }
        }
        push_axis(&mut ablated_axes, FlakeAxis::TimeOrDeadlineMargin);

        // Stage 5: Schedule / Memory-Visibility Ablation
        for seed in 1..=(self.config.schedule_probes as u64) {
            let mut req = baseline_req.clone();
            req.stage = 5;
            req.schedule_seed = seed;
            req.stale_reads = false;
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::ThreadOrAsyncScheduleRace,
                    evidence: format!(
                        "schedule interleaving probe schedule_seed={seed} flipped failure to pass"
                    ),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
        }
        push_axis(&mut ablated_axes, FlakeAxis::ThreadOrAsyncScheduleRace);

        {
            let mut req = baseline_req.clone();
            req.stage = 5;
            req.stale_reads = true;
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::JmmMemoryVisibility,
                    evidence: "enabling JMM stale_reads=true flipped failure to pass".to_owned(),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
        }
        push_axis(&mut ablated_axes, FlakeAxis::JmmMemoryVisibility);

        // Stage 6: External Wire / Fault Ablation
        if !capsule.wire_frames.is_empty() {
            let mut req = baseline_req.clone();
            req.stage = 6;
            req.replay_wire_frames = false;
            let outcome = executor.execute(&req)?;
            if is_valid_pass(&outcome) {
                return Ok(FlakeVsConsistentVerdict::ProvenFlake {
                    axis: FlakeAxis::ExternalIoOrNetworkFault,
                    evidence: format!(
                        "ablating {} recorded wire frames (replay_wire_frames=false) flipped failure to pass",
                        capsule.wire_frames.len()
                    ),
                    pass_twin_hash: outcome.event_hash,
                    fail_twin_hash,
                    threshold_ms: None,
                    polluter: None,
                    culprit_loc: outcome.culprit_loc.or(baseline_culprit),
                });
            }
            push_axis(&mut ablated_axes, FlakeAxis::ExternalIoOrNetworkFault);
        }

        // Stage 7: Invariant Failure Proof (clean uninstrumented execution)
        let stage7_req = StageRunRequest {
            stage: 7,
            target_id: baseline_req.target_id,
            worker_prefix_tests: Vec::new(),
            salt32l: baseline_req.salt32l,
            python_hash_seed: baseline_req.python_hash_seed,
            rng_seed: baseline_req.rng_seed,
            virtual_clock_epoch_ns: baseline_req.virtual_clock_epoch_ns,
            timezone: baseline_req.timezone,
            queue_delay_ms: 0,
            schedule_seed: 0,
            stale_reads: false,
            replay_wire_frames: false,
            uninstrumented: true,
        };
        let s7 = executor.execute(&stage7_req)?;
        if let Some(err) = s7.harness_error {
            return Ok(FlakeVsConsistentVerdict::Inconclusive {
                reason: format!("stage 7 uninstrumented execution harness error: {err}"),
                missing_boundaries: s7.missing_boundaries,
            });
        }
        if s7.passed {
            return Ok(FlakeVsConsistentVerdict::Inconclusive {
                reason: "stage 7 uninstrumented execution passed while instrumented replay failed"
                    .to_owned(),
                missing_boundaries: s7.missing_boundaries,
            });
        }
        if let Some(ref sig7) = s7.failure_signature {
            if sig7 != &baseline_sig {
                return Ok(FlakeVsConsistentVerdict::Inconclusive {
                    reason: format!(
                        "stage 7 uninstrumented failure signature '{sig7}' differs from baseline '{baseline_sig}'"
                    ),
                    missing_boundaries: s7.missing_boundaries,
                });
            }
        }

        Ok(FlakeVsConsistentVerdict::ProvenConsistentBug {
            signature: baseline_sig,
            ablated_axes,
            culprit_loc: s7.culprit_loc.or(baseline_culprit),
        })
    }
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

fn is_valid_pass(outcome: &StageRunOutcome) -> bool {
    outcome.passed && outcome.harness_error.is_none()
}

fn is_valid_fail(outcome: &StageRunOutcome) -> bool {
    !outcome.passed && outcome.harness_error.is_none()
}

fn push_axis(axes: &mut Vec<FlakeAxis>, axis: FlakeAxis) {
    if !axes.contains(&axis) {
        axes.push(axis);
    }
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

fn bisect_polluter<E: StageExecutor>(
    baseline_req: &StageRunRequest,
    prefix: &[String],
    executor: &mut E,
) -> Result<Option<String>> {
    if prefix.is_empty() {
        return Ok(None);
    }
    let mut candidates = prefix;
    while candidates.len() > 1 {
        let mid = candidates.len() / 2;
        let (left, right) = candidates.split_at(mid);

        let mut left_req = baseline_req.clone();
        left_req.stage = 2;
        left_req.worker_prefix_tests = left.to_vec();
        let left_out = executor.execute(&left_req)?;
        if is_valid_fail(&left_out) {
            candidates = left;
            continue;
        }

        let mut right_req = baseline_req.clone();
        right_req.stage = 2;
        right_req.worker_prefix_tests = right.to_vec();
        let right_out = executor.execute(&right_req)?;
        if is_valid_fail(&right_out) {
            candidates = right;
            continue;
        }

        // Combined multi-test interaction across both halves: cannot reduce to a single element.
        return Ok(Some(candidates.join(",")));
    }
    Ok(candidates.first().cloned())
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

    struct FnExecutor<F>(F);
    impl<F> StageExecutor for FnExecutor<F>
    where
        F: FnMut(&StageRunRequest) -> Result<StageRunOutcome>,
    {
        fn execute(&mut self, req: &StageRunRequest) -> Result<StageRunOutcome> {
            self.0(req)
        }
    }

    fn pass_outcome(hash: &str) -> StageRunOutcome {
        StageRunOutcome {
            passed: true,
            event_hash: hash.to_owned(),
            ..Default::default()
        }
    }

    fn fail_outcome(sig: &str, hash: &str, culprit: Option<&str>) -> StageRunOutcome {
        StageRunOutcome {
            passed: false,
            failure_signature: Some(sig.to_owned()),
            event_hash: hash.to_owned(),
            culprit_loc: culprit.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn stage1_non_repro_and_harness_error_inconclusive() {
        let cap = sample_capsule();
        let engine = CapsuleV2VerdictEngine::default();

        let mut exec_pass = FnExecutor(|_: &StageRunRequest| {
            Ok(StageRunOutcome {
                passed: true,
                event_hash: "pass-s1".to_owned(),
                missing_boundaries: vec!["unmanaged-thread".to_owned()],
                ..Default::default()
            })
        });
        let v = engine.evaluate(&cap, &mut exec_pass).unwrap();
        match v {
            FlakeVsConsistentVerdict::Inconclusive {
                reason,
                missing_boundaries,
            } => {
                assert!(reason.contains("passed"));
                assert_eq!(missing_boundaries, vec!["unmanaged-thread"]);
            }
            other => panic!("expected Inconclusive, got {other:?}"),
        }

        let mut exec_err = FnExecutor(|_: &StageRunRequest| {
            Ok(StageRunOutcome {
                passed: false,
                harness_error: Some("agent crashed".to_owned()),
                missing_boundaries: vec!["agent-init".to_owned()],
                ..Default::default()
            })
        });
        let v2 = engine.evaluate(&cap, &mut exec_err).unwrap();
        match v2 {
            FlakeVsConsistentVerdict::Inconclusive {
                reason,
                missing_boundaries,
            } => {
                assert!(reason.contains("agent crashed"));
                assert_eq!(missing_boundaries, vec!["agent-init"]);
            }
            other => panic!("expected Inconclusive, got {other:?}"),
        }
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
        let engine = CapsuleV2VerdictEngine::default();

        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.worker_prefix_tests.iter().any(|t| t == "Test3_Polluter") {
                Ok(fail_outcome(
                    "AssertionError:dirty",
                    "fail-polluted",
                    Some("SharedState.java:18"),
                ))
            } else {
                Ok(pass_outcome("pass-isolated"))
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

        let mut exec = FnExecutor(|req: &StageRunRequest| {
            if req.worker_prefix_tests.iter().any(|t| t == "TestInitFixture") {
                Ok(pass_outcome("pass-with-setter"))
            } else {
                Ok(fail_outcome(
                    "NullPointerException:missing",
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
        let mut exec_hash = FnExecutor(|req: &StageRunRequest| {
            if req.salt32l != Some(42) {
                Ok(pass_outcome("pass-hash"))
            } else {
                Ok(fail_outcome("AssertionError:order", "fail-hash", None))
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
                Ok(pass_outcome("pass-rng"))
            } else {
                Ok(fail_outcome("AssertionError:random", "fail-rng", None))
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
        let mut exec_stat = FnExecutor(|req: &StageRunRequest| {
            if req.rng_seed != baseline_seed {
                Ok(pass_outcome("pass-stat"))
            } else {
                Ok(fail_outcome(
                    "AssertionError:p-value 0.008",
                    "fail-stat",
                    None,
                ))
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
        let mut exec_tz = FnExecutor(|req: &StageRunRequest| {
            if req.timezone != "UTC" {
                Ok(pass_outcome("pass-tz"))
            } else {
                Ok(fail_outcome("DateMismatch", "fail-tz", None))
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
                Ok(pass_outcome("pass-delay-350"))
            } else {
                Ok(fail_outcome("TimeoutException", "fail-delay-0", None))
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

        // 3. Normal deadline margin (when baseline fails via stage 1 and delay=0 passes, delay>=350 fails)
        let base_tz = cap.entropy_header.timezone.clone();
        let base_epoch = cap.entropy_header.virtual_clock_epoch_ns;
        let mut exec_norm_delay = FnExecutor(|req: &StageRunRequest| {
            if req.stage == 1 {
                return Ok(fail_outcome("DeadlineExceeded", "fail-s1", None));
            }
            if req.stage == 4
                && req.timezone == base_tz
                && req.virtual_clock_epoch_ns == base_epoch
                && req.queue_delay_ms < 350
            {
                Ok(pass_outcome("pass-under-350"))
            } else {
                Ok(fail_outcome("DeadlineExceeded", "fail-over-350", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_norm_delay).unwrap() {
            FlakeVsConsistentVerdict::ProvenFlake {
                axis, threshold_ms, ..
            } => {
                assert_eq!(axis, FlakeAxis::TimeOrDeadlineMargin);
                assert_eq!(threshold_ms, Some(350));
            }
            other => panic!("expected TimeOrDeadlineMargin(350), got {other:?}"),
        }
    }

    #[test]
    fn stage5_schedule_race_and_jmm_memory_visibility() {
        let mut cap = sample_capsule();
        cap.env_file_table.worker_prefix_tests.clear();
        let engine = CapsuleV2VerdictEngine::default();

        // 1. ThreadOrAsyncScheduleRace
        let mut exec_sched = FnExecutor(|req: &StageRunRequest| {
            if req.schedule_seed == 3 {
                Ok(pass_outcome("pass-sched-3"))
            } else {
                Ok(fail_outcome("RaceFailure", "fail-sched-0", None))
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
                Ok(pass_outcome("pass-stale-read"))
            } else {
                Ok(fail_outcome("VisibilityBug", "fail-fresh-read", None))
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

        let mut exec_wire = FnExecutor(|req: &StageRunRequest| {
            if !req.replay_wire_frames {
                Ok(pass_outcome("pass-no-wire"))
            } else {
                Ok(fail_outcome("Http503Error", "fail-wire-503", None))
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

        // 1. Fails identically across all 7 stages + uninstrumented -> ProvenConsistentBug
        let mut exec_consistent = FnExecutor(|req: &StageRunRequest| {
            Ok(fail_outcome(
                "NullPointerException:bug",
                &format!("fail-stage-{}", req.stage),
                Some("OrderService.java:77"),
            ))
        });
        match engine.evaluate(&cap, &mut exec_consistent).unwrap() {
            FlakeVsConsistentVerdict::ProvenConsistentBug {
                signature,
                ablated_axes,
                culprit_loc,
            } => {
                assert_eq!(signature, "NullPointerException:bug");
                assert_eq!(culprit_loc, Some("OrderService.java:77".to_owned()));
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
                    passed: true,
                    event_hash: "pass-uninst".to_owned(),
                    missing_boundaries: vec!["agent-bytecode-hook".to_owned()],
                    ..Default::default()
                })
            } else {
                Ok(fail_outcome("AgentOnlyFailure", "fail-inst", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_inst_only).unwrap() {
            FlakeVsConsistentVerdict::Inconclusive {
                reason,
                missing_boundaries,
            } => {
                assert!(reason.contains("uninstrumented"));
                assert_eq!(missing_boundaries, vec!["agent-bytecode-hook"]);
            }
            other => panic!("expected Inconclusive, got {other:?}"),
        }

        // 3. Stage 7 signature mismatch -> Inconclusive
        let mut exec_mismatch = FnExecutor(|req: &StageRunRequest| {
            if req.uninstrumented {
                Ok(fail_outcome("DifferentException", "fail-diff", None))
            } else {
                Ok(fail_outcome("BaselineException", "fail-base", None))
            }
        });
        match engine.evaluate(&cap, &mut exec_mismatch).unwrap() {
            FlakeVsConsistentVerdict::Inconclusive { reason, .. } => {
                assert!(reason.contains("differs"));
            }
            other => panic!("expected Inconclusive on mismatch, got {other:?}"),
        }
    }
}
