use crate::schema::{CanonicalEvent, DivergenceInfo, EventKind};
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
    let mut events = Vec::with_capacity(bytes.iter().filter(|&&b| b == b'\n').count());
    let mut canonical_buf = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        events.push(validate_canonical_line(line, idx, &mut canonical_buf)?);
    }
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bail!("events.jsonl must terminate with a single '\\n'");
    }
    Ok((events, compute_event_hash(bytes)))
}

/// Streaming twin of [`read_and_validate_events`] for callers that only need some events: reads
/// the file incrementally, applies the same per-line validation, and hands each event to `f`
/// without computing the hash or holding the whole log. Success iff `read_and_validate_events`
/// would succeed, with the same events in the same order. On any failure the file is re-read by
/// `read_and_validate_events` so the returned error (precedence and text) is exactly its error;
/// callers must therefore discard what `f` collected when this returns `Err`.
pub fn for_each_validated_event(path: &Path, mut f: impl FnMut(CanonicalEvent)) -> Result<()> {
    match stream_validated_events(path, &mut f) {
        Ok(()) => Ok(()),
        Err(stream_err) => match read_and_validate_events(path) {
            Err(e) => Err(e),
            // File changed between the two reads: report the streaming error.
            Ok(_) => Err(stream_err),
        },
    }
}

fn stream_validated_events(path: &Path, f: &mut impl FnMut(CanonicalEvent)) -> Result<()> {
    use std::io::BufRead;
    let file = fs::File::open(path)?;
    let mut reader = std::io::BufReader::with_capacity(1 << 16, file);
    let mut buf = Vec::new();
    let mut canonical_buf = Vec::new();
    let mut idx = 0usize;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        // Mirror `str::lines`: strip "\n" and then one "\r". A final line without "\n" is an
        // error for the whole file; let the reference path word it.
        if buf.pop() != Some(b'\n') {
            bail!("events.jsonl must terminate with a single '\\n'");
        }
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        let line = std::str::from_utf8(&buf)?;
        f(validate_canonical_line(line, idx, &mut canonical_buf)?);
        idx += 1;
    }
}

/// Validate one `events.jsonl` line (as yielded by `str::lines`, 0-based `idx`): the fast
/// canonical parser first, then the serde parse + re-serialize + compare reference path, which
/// alone decides (and words) every rejection. `canonical_buf` is a reusable scratch buffer.
fn validate_canonical_line(
    line: &str,
    idx: usize,
    canonical_buf: &mut Vec<u8>,
) -> Result<CanonicalEvent> {
    if line.is_empty() {
        bail!("unexpected empty line at line {} in events.jsonl", idx + 1);
    }
    if let Some(ev) = parse_canonical_line(line) {
        return Ok(ev);
    }
    let ev: CanonicalEvent = serde_json::from_str(line)
        .with_context(|| format!("failed to parse CanonicalEvent at line {}", idx + 1))?;
    canonical_buf.clear();
    serde_json::to_writer(&mut *canonical_buf, &ev)?;
    if line.as_bytes() != canonical_buf.as_slice() {
        bail!(
            "non-canonical JSON formatting at line {}:\n  actual:    {}\n  canonical: {}",
            idx + 1,
            line,
            String::from_utf8_lossy(canonical_buf)
        );
    }
    Ok(ev)
}

/// Fast path for one byte-exact canonical line, i.e. exactly what
/// `serde_json::to_string(&CanonicalEvent)` emits. Returns `None` for anything it does not
/// positively recognise (any `\u`/`\/` escape, raw control byte, unknown kind, whitespace,
/// field order, trailing bytes, ...); callers then fall back to serde, so accept/reject decisions
/// and error messages are unchanged. Invariant: `Some(ev)` implies
/// `serde_json::to_string(&ev) == line`.
pub(crate) fn parse_canonical_line(line: &str) -> Option<CanonicalEvent> {
    let b = line.as_bytes();
    let mut i = 0usize;
    fast_lit(b, &mut i, b"{\"step\":")?;
    let step = fast_u64(b, &mut i)?;
    fast_lit(b, &mut i, b",\"t\":")?;
    let t = fast_u64(b, &mut i)?;
    fast_lit(b, &mut i, b",\"tid\":")?;
    let tid = fast_str(line, &mut i)?;
    fast_lit(b, &mut i, b",\"kind\":\"")?;
    let kind_start = i;
    while *b.get(i)? != b'"' {
        i += 1;
    }
    let kind = fast_kind(&b[kind_start..i])?;
    i += 1;
    fast_lit(b, &mut i, b",\"op\":")?;
    let op = fast_str(line, &mut i)?;
    fast_lit(b, &mut i, b",\"loc\":")?;
    let loc = fast_str(line, &mut i)?;
    fast_lit(b, &mut i, b",\"res\":")?;
    let res = fast_str(line, &mut i)?;
    fast_lit(b, &mut i, b",\"detail\":")?;
    let detail = fast_str(line, &mut i)?;
    fast_lit(b, &mut i, b"}")?;
    if i != b.len() {
        return None;
    }
    Some(CanonicalEvent {
        step,
        t,
        tid,
        kind,
        op,
        loc,
        res,
        detail,
    })
}

#[inline]
fn fast_lit(b: &[u8], i: &mut usize, lit: &[u8]) -> Option<()> {
    if b.get(*i..*i + lit.len())? == lit {
        *i += lit.len();
        Some(())
    } else {
        None
    }
}

/// Plain decimal u64 as serde_json writes it: at least one digit, no leading zero, no overflow.
#[inline]
fn fast_u64(b: &[u8], i: &mut usize) -> Option<u64> {
    let start = *i;
    let mut v: u64 = 0;
    while let Some(&c) = b.get(*i) {
        if !c.is_ascii_digit() {
            break;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
        *i += 1;
    }
    let n = *i - start;
    if n == 0 || (n > 1 && b[start] == b'0') {
        return None;
    }
    Some(v)
}

/// A JSON string as serde_json writes it: raw bytes except `"`, `\` and control bytes, which
/// must use the short escapes serde emits (`\"` `\\` `\n` `\r` `\t` `\b` `\f`). Any other
/// escape or a raw control byte yields `None`. All stop bytes are ASCII, so slicing `s` at them
/// stays on char boundaries.
#[inline]
fn fast_str(s: &str, i: &mut usize) -> Option<String> {
    let b = s.as_bytes();
    if *b.get(*i)? != b'"' {
        return None;
    }
    *i += 1;
    let start = *i;
    loop {
        match *b.get(*i)? {
            b'"' => {
                let out = s[start..*i].to_owned();
                *i += 1;
                return Some(out);
            }
            b'\\' => break,
            0x00..=0x1f => return None,
            _ => *i += 1,
        }
    }
    let mut out = String::with_capacity(*i - start + 16);
    out.push_str(&s[start..*i]);
    loop {
        match *b.get(*i)? {
            b'"' => {
                *i += 1;
                return Some(out);
            }
            b'\\' => {
                out.push(match *b.get(*i + 1)? {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    _ => return None,
                });
                *i += 2;
            }
            0x00..=0x1f => return None,
            _ => {
                let run = *i;
                while let Some(&c) = b.get(*i) {
                    if c == b'"' || c == b'\\' || c < 0x20 {
                        break;
                    }
                    *i += 1;
                }
                out.push_str(&s[run..*i]);
            }
        }
    }
}

/// Exact serde (`SCREAMING_SNAKE_CASE`) names of [`EventKind`]; anything else falls back to serde.
#[inline]
fn fast_kind(name: &[u8]) -> Option<EventKind> {
    Some(match name {
        b"RUN_START" => EventKind::RunStart,
        b"THREAD_CREATE" => EventKind::ThreadCreate,
        b"THREAD_START" => EventKind::ThreadStart,
        b"THREAD_END" => EventKind::ThreadEnd,
        b"STEP" => EventKind::Step,
        b"SYNC_TRY" => EventKind::SyncTry,
        b"SYNC_ACQUIRE" => EventKind::SyncAcquire,
        b"SYNC_BLOCK" => EventKind::SyncBlock,
        b"SYNC_RELEASE" => EventKind::SyncRelease,
        b"SLEEP" => EventKind::Sleep,
        b"CLOCK_JUMP" => EventKind::ClockJump,
        b"RANDOM" => EventKind::Random,
        b"MEM_READ" => EventKind::MemRead,
        b"MEM_WRITE" => EventKind::MemWrite,
        b"UNMANAGED" => EventKind::Unmanaged,
        b"EXTERNAL_IO" => EventKind::ExternalIo,
        b"DEADLOCK" => EventKind::Deadlock,
        b"TIMEOUT" => EventKind::Timeout,
        b"RUN_END" => EventKind::RunEnd,
        _ => return None,
    })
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
    schedule_divergence_iter(
        passing.iter().filter(|e| e.step >= 1),
        failing.iter().filter(|e| e.step >= 1),
    )
}

/// Allocation-free core of [`find_schedule_divergence`] over already-filtered event streams:
/// compares `(step, tid, kind, op, loc, res)` pairwise; the first index where they differ, or
/// where one stream ends before the other, is the shared prefix length.
pub(crate) fn schedule_divergence_iter<'a>(
    mut pass_steps: impl Iterator<Item = &'a CanonicalEvent>,
    mut fail_steps: impl Iterator<Item = &'a CanonicalEvent>,
) -> (usize, Option<DivergenceInfo>) {
    let mut i = 0usize;
    loop {
        match (pass_steps.next(), fail_steps.next()) {
            (Some(p), Some(f)) => {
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
                i += 1;
            }
            (None, None) => return (i, None),
            (p, f) => {
                let step = f.or(p).map(|e| e.step).unwrap_or(1);
                let exp = p
                    .map(format_event_summary)
                    .unwrap_or_else(|| "<EOF>".to_string());
                let act = f
                    .map(format_event_summary)
                    .unwrap_or_else(|| "<EOF>".to_string());
                return (
                    i,
                    Some(DivergenceInfo {
                        step,
                        expected: exp,
                        actual: act,
                    }),
                );
            }
        }
    }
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

    /// Pure-serde reference: the pre-fast-path implementation of `validate_events_bytes`.
    fn reference_validate(bytes: &[u8]) -> Result<(Vec<CanonicalEvent>, String)> {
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

    fn assert_same_as_reference(bytes: &[u8]) {
        let got = validate_events_bytes(bytes).map_err(|e| format!("{e:#}"));
        let want = reference_validate(bytes).map_err(|e| format!("{e:#}"));
        assert_eq!(got, want, "input: {:?}", String::from_utf8_lossy(bytes));
    }

    const ALL_KINDS: [EventKind; 19] = [
        EventKind::RunStart,
        EventKind::ThreadCreate,
        EventKind::ThreadStart,
        EventKind::ThreadEnd,
        EventKind::Step,
        EventKind::SyncTry,
        EventKind::SyncAcquire,
        EventKind::SyncBlock,
        EventKind::SyncRelease,
        EventKind::Sleep,
        EventKind::ClockJump,
        EventKind::Random,
        EventKind::MemRead,
        EventKind::MemWrite,
        EventKind::Unmanaged,
        EventKind::ExternalIo,
        EventKind::Deadlock,
        EventKind::Timeout,
        EventKind::RunEnd,
    ];

    /// Exhaustive match: adding an `EventKind` variant breaks compilation here until
    /// `ALL_KINDS` (and so the fast kind table test) is updated.
    fn kind_index(k: EventKind) -> usize {
        match k {
            EventKind::RunStart => 0,
            EventKind::ThreadCreate => 1,
            EventKind::ThreadStart => 2,
            EventKind::ThreadEnd => 3,
            EventKind::Step => 4,
            EventKind::SyncTry => 5,
            EventKind::SyncAcquire => 6,
            EventKind::SyncBlock => 7,
            EventKind::SyncRelease => 8,
            EventKind::Sleep => 9,
            EventKind::ClockJump => 10,
            EventKind::Random => 11,
            EventKind::MemRead => 12,
            EventKind::MemWrite => 13,
            EventKind::Unmanaged => 14,
            EventKind::ExternalIo => 15,
            EventKind::Deadlock => 16,
            EventKind::Timeout => 17,
            EventKind::RunEnd => 18,
        }
    }

    #[test]
    fn fast_kind_table_matches_serde_names() {
        for (i, k) in ALL_KINDS.iter().enumerate() {
            assert_eq!(kind_index(*k), i);
            let quoted = serde_json::to_string(k).unwrap();
            let name = &quoted[1..quoted.len() - 1];
            assert_eq!(fast_kind(name.as_bytes()), Some(*k), "{name}");
            assert_eq!(fast_kind(name.to_ascii_lowercase().as_bytes()), None);
        }
    }

    fn corpus() -> Vec<CanonicalEvent> {
        let strings = [
            "",
            "T0",
            "a\"b",
            "back\\slash",
            "nl\nx",
            "tab\tcr\r",
            "bs\u{8}ff\u{c}",
            "ctl\u{1}\u{1f}",
            "del\u{7f}",
            "caf\u{e9} \u{1F600} \u{4e2d}",
            "slash/ok",
            "\"\\\n\"",
            "plain java.util.concurrent.locks.ReentrantLock@1a2b:Foo.java:42",
        ];
        let nums = [0u64, 1, 9, 10, 42, 1_000_000, u64::MAX - 1, u64::MAX];
        let mut out = Vec::new();
        let mut n = 0usize;
        for kind in ALL_KINDS {
            for s in strings {
                let num = nums[n % nums.len()];
                let other = strings[(n + 3) % strings.len()];
                n += 1;
                out.push(CanonicalEvent {
                    step: num,
                    t: nums[(n * 5) % nums.len()],
                    tid: s.to_string(),
                    kind,
                    op: other.to_string(),
                    loc: s.to_string(),
                    res: other.to_string(),
                    detail: s.to_string(),
                });
            }
        }
        out
    }

    #[test]
    fn fast_line_parser_matches_serde_on_corpus() {
        let events = corpus();
        let mut fast_hits = 0usize;
        for ev in &events {
            let line = serde_json::to_string(ev).unwrap();
            let serde_ev: CanonicalEvent = serde_json::from_str(&line).unwrap();
            assert_eq!(&serde_ev, ev);
            match parse_canonical_line(&line) {
                Some(fast) => {
                    fast_hits += 1;
                    assert_eq!(fast, serde_ev, "{line}");
                    assert_eq!(serde_json::to_string(&fast).unwrap(), line);
                }
                // Only `\u00XX` escapes (control chars serde writes long-form) may miss.
                None => assert!(line.contains("\\u00"), "fast path missed {line}"),
            }
        }
        assert!(fast_hits > events.len() / 2);

        let bytes = serialize_events(&events).unwrap();
        let (parsed, hash) = validate_events_bytes(&bytes).unwrap();
        let (ref_parsed, ref_hash) = reference_validate(&bytes).unwrap();
        assert_eq!(parsed, ref_parsed);
        assert_eq!(parsed, events);
        assert_eq!(hash, ref_hash);
    }

    #[test]
    fn streaming_validation_matches_read_and_validate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let good = serialize_events(&corpus()).unwrap();
        let line = "{\"step\":1,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"\",\"loc\":\"\",\"res\":\"\",\"detail\":\"\"}";
        let cases: Vec<Vec<u8>> = vec![
            good.clone(),
            Vec::new(),
            format!("{line}\r\n{line}\r\n").into_bytes(),
            format!("{line}\n{line}").into_bytes(),
            format!("{line}\n\n{line}\n").into_bytes(),
            b"\n".to_vec(),
            format!("{line}\n{}\n", line.replace("\"t\":0", "\"t\": 0")).into_bytes(),
            format!("{line}\nnot json\n").into_bytes(),
            // Line error early, invalid UTF-8 later: the whole-file UTF-8 error must win.
            [format!("{line}\nnot json\n{line}\n").as_bytes(), b"\xff\n"].concat(),
            [good.as_slice(), b"\xff"].concat(),
        ];
        for bytes in &cases {
            fs::write(&path, bytes).unwrap();
            let mut streamed = Vec::new();
            let got = for_each_validated_event(&path, |ev| streamed.push(ev))
                .map(|()| streamed)
                .map_err(|e| format!("{e:#}"));
            let want = read_and_validate_events(&path)
                .map(|(evs, _)| evs)
                .map_err(|e| format!("{e:#}"));
            assert_eq!(got, want, "input: {:?}", String::from_utf8_lossy(bytes));
        }
        let missing = dir.path().join("missing.jsonl");
        assert_eq!(
            format!("{:#}", for_each_validated_event(&missing, |_| {}).unwrap_err()),
            format!("{:#}", read_and_validate_events(&missing).unwrap_err())
        );
    }

    #[test]
    fn fast_line_parser_rejections_match_reference() {
        let good = "{\"step\":1,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"line\",\"loc\":\"a.py:1\",\"res\":\"\",\"detail\":\"\"}";
        let cases: Vec<String> = vec![
            format!("{good}\n"),
            good.replace("\"step\":1", "\"step\":01"),
            good.replace("\"step\":1", "\"step\":+1"),
            good.replace("\"step\":1", "\"step\":-1"),
            good.replace("\"step\":1", "\"step\":1.0"),
            good.replace("\"step\":1", "\"step\":100000000000000000000"),
            good.replace("\"step\":1", "\"step\":18446744073709551616"),
            good.replace("\"step\":1", "\"step\":18446744073709551615"),
            good.replace("\"t\":0", "\"t\":00"),
            good.replace("\"t\":0", "\"t\": 0"),
            good.replace(",\"tid\"", " ,\"tid\""),
            format!(" {good}"),
            format!("{good} "),
            format!("{good}\t"),
            format!("{good}x"),
            good.replace("\"step\":1,\"t\":0", "\"t\":0,\"step\":1"),
            good.replace("\"detail\":\"\"", "\"detail\":\"\",\"extra\":1"),
            good.replace(",\"detail\":\"\"", ""),
            good.replace("\"STEP\"", "\"step\""),
            good.replace("\"STEP\"", "\"NOPE\""),
            good.replace("\"STEP\"", "\"ST\\u0045P\""),
            good.replace("a.py:1", "a\\/b.py:1"),
            good.replace("a.py:1", "\\u0041.py:1"),
            good.replace("a.py:1", "a\\u0001"),
            good.replace("a.py:1", "a\u{1}"),
            good.replace("a.py:1", "a\\x"),
            good.replace("a.py:1", "a\\"),
            good.replace("\"line\"", "line"),
            good.replace("\"line\"", "null"),
            good.replace("\"step\":1", "\"step\":\"1\""),
        ];
        for case in &cases {
            let with_nl = if case.ends_with('\n') {
                case.clone()
            } else {
                format!("{case}\n")
            };
            assert_same_as_reference(with_nl.as_bytes());
        }
        // Whole-file shapes: CRLF, missing final newline, empty lines, empty file, bad UTF-8.
        let two = format!("{good}\n{good}\n");
        for bytes in [
            format!("{good}\r\n{good}\r\n").into_bytes(),
            good.as_bytes().to_vec(),
            format!("{good}\n{good}").into_bytes(),
            format!("{good}\n\n{good}\n").into_bytes(),
            b"\n".to_vec(),
            Vec::new(),
            two.clone().into_bytes(),
            [good.as_bytes(), b"\xff\n"].concat(),
        ] {
            assert_same_as_reference(&bytes);
        }
        // Single-byte mutations of a canonical line with escapes: outcome and error text match.
        let base = "{\"step\":12,\"t\":3,\"tid\":\"T1\",\"kind\":\"MEM_WRITE\",\"op\":\"a\\\"b\",\"loc\":\"x\\\\y\\n\",\"res\":\"r\",\"detail\":\"d\\t\"}";
        assert!(parse_canonical_line(base).is_some());
        let subs = [b'0', b'9', b'"', b'\\', b',', b':', b' ', b'{', b'}', b'u', b'n', b'/', b'A', 0x01, 0x7f];
        for pos in 0..base.len() {
            for &sub in &subs {
                let mut bytes = base.as_bytes().to_vec();
                bytes[pos] = sub;
                bytes.push(b'\n');
                assert_same_as_reference(&bytes);
            }
            let mut deleted = base.as_bytes().to_vec();
            deleted.remove(pos);
            deleted.push(b'\n');
            assert_same_as_reference(&deleted);
        }
    }
}
