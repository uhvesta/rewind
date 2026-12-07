use crate::schema::StrategyKind;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;

pub const SCHEDULE_MAGIC: &[u8; 4] = b"RWND";
pub const SCHEDULE_VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DecisionKind {
    Run = 0,
    ClockJump = 1,
    Unblock = 2,
    ThreadExit = 3,
}

impl DecisionKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(DecisionKind::Run),
            1 => Ok(DecisionKind::ClockJump),
            2 => Ok(DecisionKind::Unblock),
            3 => Ok(DecisionKind::ThreadExit),
            other => bail!("invalid schedule decision_kind byte: {other}"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DecisionKind::Run => "run",
            DecisionKind::ClockJump => "clock_jump",
            DecisionKind::Unblock => "unblock",
            DecisionKind::ThreadExit => "thread_exit",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScheduleStep {
    pub thread_id: u32,
    pub kind: DecisionKind,
    pub clock_advance_ns: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Schedule {
    pub version: u16,
    pub flags: u16,
    pub seed: u64,
    pub steps: Vec<ScheduleStep>,
}

impl Schedule {
    pub fn new(seed: u64, steps: Vec<ScheduleStep>) -> Self {
        Self {
            version: SCHEDULE_VERSION,
            flags: 0,
            seed,
            steps,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(16 + self.steps.len() * 3);
        out.extend_from_slice(SCHEDULE_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.seed.to_le_bytes());

        for (idx, step) in self.steps.iter().enumerate() {
            encode_uleb128(step.thread_id as u64, &mut out);
            out.push(step.kind as u8);
            match (step.kind, step.clock_advance_ns) {
                (DecisionKind::ClockJump, Some(delta)) => {
                    encode_uleb128(delta, &mut out);
                }
                (DecisionKind::ClockJump, None) => {
                    bail!("schedule step {} has ClockJump without clock_advance_ns", idx + 1);
                }
                (_, Some(_)) => {
                    bail!(
                        "schedule step {} has clock_advance_ns on non-ClockJump kind {:?}",
                        idx + 1,
                        step.kind
                    );
                }
                (_, None) => {}
            }
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 16 {
            bail!("schedule.bin too short: {} bytes (expected >= 16)", bytes.len());
        }
        if &bytes[0..4] != SCHEDULE_MAGIC {
            bail!("invalid schedule.bin magic: {:?}", &bytes[0..4]);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != SCHEDULE_VERSION {
            bail!("unsupported schedule.bin version: {version}");
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let seed = u64::from_le_bytes(bytes[8..16].try_into().unwrap());

        let mut pos = 16usize;
        let mut steps = Vec::new();
        while pos < bytes.len() {
            let thread_id_u64 = decode_uleb128(bytes, &mut pos)
                .with_context(|| format!("decoding thread_id at step {}", steps.len() + 1))?;
            let thread_id = u32::try_from(thread_id_u64)
                .with_context(|| format!("thread_id overflow at step {}: {thread_id_u64}", steps.len() + 1))?;
            if pos >= bytes.len() {
                bail!("unexpected EOF reading decision_kind at step {}", steps.len() + 1);
            }
            let kind = DecisionKind::from_u8(bytes[pos])?;
            pos += 1;
            let clock_advance_ns = if kind == DecisionKind::ClockJump {
                let delta = decode_uleb128(bytes, &mut pos)
                    .with_context(|| format!("decoding clock_advance_ns at step {}", steps.len() + 1))?;
                Some(delta)
            } else {
                None
            };
            steps.push(ScheduleStep {
                thread_id,
                kind,
                clock_advance_ns,
            });
        }

        Ok(Self {
            version,
            flags,
            seed,
            steps,
        })
    }

    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        let bytes = self.encode()?;
        fs::write(path, bytes)
            .with_context(|| format!("failed to write schedule file {}", path.display()))
    }

    pub fn read_from_file(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read schedule file {}", path.display()))?;
        Self::decode(&bytes)
    }

    pub fn render_debug_txt(&self, run_id: &str, strategy: StrategyKind, depth: u32) -> String {
        let mut out = format!(
            "# rewind schedule v1 run_id={run_id} seed={} strategy={strategy} depth={depth}\n",
            self.seed
        );
        let mut vtime_ns: u64 = 0;
        for (idx, step) in self.steps.iter().enumerate() {
            let step_num = idx + 1;
            if let Some(delta) = step.clock_advance_ns {
                vtime_ns = vtime_ns.saturating_add(delta);
                out.push_str(&format!(
                    "step={step_num:06} tid=T{} kind={} delta_ns={} vtime_ns={}\n",
                    step.thread_id,
                    step.kind.as_str(),
                    delta,
                    vtime_ns
                ));
            } else {
                out.push_str(&format!(
                    "step={step_num:06} tid=T{} kind={} vtime_ns={}\n",
                    step.thread_id,
                    step.kind.as_str(),
                    vtime_ns
                ));
            }
        }
        out
    }
}

pub fn encode_uleb128(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

pub fn decode_uleb128(bytes: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        if *pos >= bytes.len() {
            bail!("unexpected EOF in LEB128 varint");
        }
        let byte = bytes[*pos];
        *pos += 1;
        let low = (byte & 0x7F) as u64;
        if shift == 63 && low > 1 {
            bail!("LEB128 u64 overflow");
        }
        result |= low << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 70 {
            bail!("LEB128 varint exceeds 10 bytes");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_bin_leb128_roundtrip_and_txt_render() {
        let sched = Schedule::new(
            42,
            vec![
                ScheduleStep {
                    thread_id: 0,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                ScheduleStep {
                    thread_id: 1,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                ScheduleStep {
                    thread_id: 130,
                    kind: DecisionKind::ClockJump,
                    clock_advance_ns: Some(10_000_000),
                },
                ScheduleStep {
                    thread_id: 2,
                    kind: DecisionKind::Unblock,
                    clock_advance_ns: None,
                },
                ScheduleStep {
                    thread_id: 3,
                    kind: DecisionKind::ThreadExit,
                    clock_advance_ns: None,
                },
            ],
        );

        let encoded = sched.encode().unwrap();
        assert_eq!(&encoded[0..4], b"RWND");
        assert_eq!(u16::from_le_bytes([encoded[4], encoded[5]]), 1);
        assert_eq!(u16::from_le_bytes([encoded[6], encoded[7]]), 0);
        assert_eq!(u64::from_le_bytes(encoded[8..16].try_into().unwrap()), 42);

        let decoded = Schedule::decode(&encoded).unwrap();
        assert_eq!(decoded, sched);

        let txt = decoded.render_debug_txt("a1b2c3d4", StrategyKind::Pct, 3);
        assert!(txt.starts_with("# rewind schedule v1 run_id=a1b2c3d4 seed=42 strategy=pct depth=3\n"));
        assert!(txt.contains("step=000003 tid=T130 kind=clock_jump delta_ns=10000000 vtime_ns=10000000\n"));
        assert!(txt.contains("step=000004 tid=T2 kind=unblock vtime_ns=10000000\n"));
    }

    #[test]
    fn leb128_boundary_values() {
        for v in [0u64, 1, 127, 128, 16383, 16384, u32::MAX as u64, u64::MAX] {
            let mut buf = Vec::new();
            encode_uleb128(v, &mut buf);
            let mut pos = 0;
            let got = decode_uleb128(&buf, &mut pos).unwrap();
            assert_eq!(got, v);
            assert_eq!(pos, buf.len());
        }
    }
}
