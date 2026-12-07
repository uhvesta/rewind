use crate::schema::{CanonicalEvent, DivergenceInfo};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

pub fn serialize_event(event: &CanonicalEvent) -> Result<String> {
    let mut line = serde_json::to_string(event)?;
    line.push('\n');
    Ok(line)
}

pub fn serialize_events(events: &[CanonicalEvent]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for ev in events {
        let mut line = serde_json::to_string(ev)?;
        line.push('\n');
        out.extend_from_slice(line.as_bytes());
    }
    Ok(out)
}

pub fn compute_event_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{}", hex::encode(digest))
}

/// Read `events.jsonl`, validate every line parses and matches canonical serialization,
/// and return `(events, event_hash)` computed over the exact UTF-8 bytes.
pub fn read_and_validate_events(path: &Path) -> Result<(Vec<CanonicalEvent>, String)> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read events file {}", path.display()))?;
    validate_events_bytes(&bytes)
        .with_context(|| format!("invalid canonical events in {}", path.display()))
}

pub fn validate_events_bytes(bytes: &[u8]) -> Result<(Vec<CanonicalEvent>, String)> {
    let text = std::str::from_utf8(bytes).context("events.jsonl is not valid UTF-8")?;
    let mut events = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.is_empty() {
            bail!("unexpected empty line at line {} in events.jsonl", idx + 1);
        }
        let ev: CanonicalEvent = serde_json::from_str(line)
            .with_context(|| format!("failed to parse CanonicalEvent at line {}", idx + 1))?;
        let canonical = serde_json::to_string(&ev)?;
        if line != canonical {
            bail!(
                "non-canonical JSON formatting at line {}:\n  actual:    {}\n  canonical: {}",
                idx + 1,
                line,
                canonical
            );
        }
        events.push(ev);
    }
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bail!("events.jsonl must terminate with a single '\\n'");
    }
    Ok((events, compute_event_hash(bytes)))
}

pub fn format_event_summary(ev: &CanonicalEvent) -> String {
    let mut s = format!("{} {} {}", ev.tid, ev.kind, ev.op);
    if !ev.loc.is_empty() {
        s.push_str(&format!(" at {}", ev.loc));
    }
    if !ev.res.is_empty() {
        s.push_str(&format!(" res={}", ev.res));
    }
    if !ev.detail.is_empty() {
        s.push_str(&format!(" ({})", ev.detail));
    }
    s
}

/// Compare two event streams for exact replay parity.
pub fn find_replay_divergence(
    expected: &[CanonicalEvent],
    actual: &[CanonicalEvent],
) -> Option<DivergenceInfo> {
    let min_len = expected.len().min(actual.len());
    for i in 0..min_len {
        if expected[i] != actual[i] {
            return Some(DivergenceInfo {
                step: actual[i].step.max(expected[i].step),
                expected: format_event_summary(&expected[i]),
                actual: format_event_summary(&actual[i]),
            });
        }
    }
    if expected.len() != actual.len() {
        let step = expected
            .get(min_len)
            .or_else(|| actual.get(min_len))
            .map(|e| e.step)
            .unwrap_or(0);
        let exp = expected
            .get(min_len)
            .map(format_event_summary)
            .unwrap_or_else(|| "<EOF>".to_string());
        let act = actual
            .get(min_len)
            .map(format_event_summary)
            .unwrap_or_else(|| "<EOF>".to_string());
        return Some(DivergenceInfo {
            step,
            expected: exp,
            actual: act,
        });
    }
    None
}

/// Compare passing vs failing event streams for `step >= 1` using `(step, tid, kind, op, loc, res)`.
/// Returns `(shared_prefix_len, Option<DivergenceInfo>)`.
pub fn find_schedule_divergence(
    passing: &[CanonicalEvent],
    failing: &[CanonicalEvent],
) -> (usize, Option<DivergenceInfo>) {
    let pass_steps: Vec<&CanonicalEvent> = passing.iter().filter(|e| e.step >= 1).collect();
    let fail_steps: Vec<&CanonicalEvent> = failing.iter().filter(|e| e.step >= 1).collect();

    let min_len = pass_steps.len().min(fail_steps.len());
    for i in 0..min_len {
        let p = pass_steps[i];
        let f = fail_steps[i];
        if (p.step, &p.tid, p.kind, &p.op, &p.loc, &p.res)
            != (f.step, &f.tid, f.kind, &f.op, &f.loc, &f.res)
        {
            return (
                i,
                Some(DivergenceInfo {
                    step: f.step.min(p.step).max(1),
                    expected: format_event_summary(p),
                    actual: format_event_summary(f),
                }),
            );
        }
    }

    if pass_steps.len() != fail_steps.len() {
        let step = fail_steps
            .get(min_len)
            .or_else(|| pass_steps.get(min_len))
            .map(|e| e.step)
            .unwrap_or(1);
        let exp = pass_steps
            .get(min_len)
            .copied()
            .map(format_event_summary)
            .unwrap_or_else(|| "<EOF>".to_string());
        let act = fail_steps
            .get(min_len)
            .copied()
            .map(format_event_summary)
            .unwrap_or_else(|| "<EOF>".to_string());
        return (
            min_len,
            Some(DivergenceInfo {
                step,
                expected: exp,
                actual: act,
            }),
        );
    }

    (min_len, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::EventKind;

    #[test]
    fn canonical_events_jsonl_and_sha256_hash() {
        let events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: "".to_string(),
                res: "".to_string(),
                detail: "seed=42".to_string(),
            },
            CanonicalEvent {
                step: 1,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "line".to_string(),
                loc: "tests/test_counter.py:12".to_string(),
                res: "".to_string(),
                detail: "".to_string(),
            },
        ];

        let bytes = serialize_events(&events).unwrap();
        let expected_text = concat!(
            "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"seed=42\"}\n",
            "{\"step\":1,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"line\",\"loc\":\"tests/test_counter.py:12\",\"res\":\"\",\"detail\":\"\"}\n",
        );
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), expected_text);

        let (parsed, hash) = validate_events_bytes(&bytes).unwrap();
        assert_eq!(parsed, events);
        assert_eq!(hash, compute_event_hash(expected_text.as_bytes()));
        assert!(hash.starts_with("sha256:"));
        assert_eq!(hash.len(), 7 + 64);
    }

    #[test]
    fn rejects_non_canonical_whitespace() {
        let bad = b"{\"step\": 0, \"t\": 0, \"tid\": \"T0\", \"kind\": \"RUN_START\", \"op\": \"\", \"loc\": \"\", \"res\": \"\", \"detail\": \"\"}\n";
        assert!(validate_events_bytes(bad).is_err());
    }
}
