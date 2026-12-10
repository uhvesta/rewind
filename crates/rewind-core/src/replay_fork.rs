//! Reconstruct single-JVM test execution order from CI JUnit XML (`TEST-*.xml`) artifacts.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

/// Timing and failure metadata extracted from a single JUnit `<testsuite>` element.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JunitSuiteTiming {
    pub class_name: String,
    pub suite_name: String,
    pub hostname: String,
    pub timestamp: String,
    pub timestamp_epoch_ms: Option<i64>,
    pub time_secs: f64,
    pub tests: u64,
    pub failures: u64,
    pub errors: u64,
    pub skipped: u64,
    pub xml_path: String,
}

/// Reconstructed single-JVM replay plan for reproducing order-dependent test pollution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayForkPlan {
    pub xml_dir: String,
    pub selected_hostname: Option<String>,
    pub available_hostnames: Vec<String>,
    pub suites: Vec<JunitSuiteTiming>,
    pub ordered_classes: Vec<String>,
    pub failing_classes: Vec<String>,
    pub target_string: String,
}

#[derive(Debug)]
struct XmlTag {
    name: String,
    attrs: BTreeMap<String, String>,
    is_closing: bool,
    is_self_closing: bool,
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn find_tag_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn parse_xml_tag(raw_inside: &str) -> Option<XmlTag> {
    let mut s = raw_inside.trim();
    if s.is_empty() {
        return None;
    }
    let is_closing = if let Some(stripped) = s.strip_prefix('/') {
        s = stripped.trim_start();
        true
    } else {
        false
    };
    let is_self_closing = if !is_closing && s.ends_with('/') {
        s = s[..s.len() - 1].trim_end();
        true
    } else {
        false
    };

    let name_end = s.find(char::is_whitespace).unwrap_or(s.len());
    let name = s[..name_end].to_string();
    if name.is_empty() {
        return None;
    }

    let mut attrs = BTreeMap::new();
    if !is_closing && name_end < s.len() {
        let mut rest = s[name_end..].trim_start();
        while !rest.is_empty() {
            let Some(eq_idx) = rest.find('=') else {
                break;
            };
            let key = rest[..eq_idx].trim().to_string();
            rest = rest[eq_idx + 1..].trim_start();
            let Some(first) = rest.chars().next() else {
                break;
            };
            if first == '"' || first == '\'' {
                let after_quote = &rest[first.len_utf8()..];
                if let Some(end_q) = after_quote.find(first) {
                    let val = unescape_xml(&after_quote[..end_q]);
                    if !key.is_empty() {
                        attrs.insert(key, val);
                    }
                    rest = after_quote[end_q + first.len_utf8()..].trim_start();
                } else {
                    break;
                }
            } else {
                let end_v = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let val = unescape_xml(&rest[..end_v]);
                if !key.is_empty() {
                    attrs.insert(key, val);
                }
                rest = rest[end_v..].trim_start();
            }
        }
    }

    Some(XmlTag {
        name,
        attrs,
        is_closing,
        is_self_closing,
    })
}

fn parse_junit_timestamp_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt.and_utc().timestamp_millis());
        }
    }
    None
}

struct ActiveSuite {
    suite_name: String,
    fallback_classname: Option<String>,
    hostname: String,
    timestamp: String,
    timestamp_epoch_ms: Option<i64>,
    time_secs: f64,
    tests_attr: Option<u64>,
    failures_attr: Option<u64>,
    errors_attr: Option<u64>,
    skipped_attr: Option<u64>,
    counted_tests: u64,
    counted_failures: u64,
    counted_errors: u64,
    counted_skipped: u64,
}

impl ActiveSuite {
    fn finish(self, xml_path: &str, default_stem: &str) -> JunitSuiteTiming {
        let class_name = if !self.suite_name.is_empty() {
            self.suite_name.clone()
        } else if let Some(cls) = self.fallback_classname.filter(|s| !s.is_empty()) {
            cls
        } else {
            default_stem.to_string()
        };

        JunitSuiteTiming {
            class_name,
            suite_name: self.suite_name,
            hostname: self.hostname,
            timestamp: self.timestamp,
            timestamp_epoch_ms: self.timestamp_epoch_ms,
            time_secs: self.time_secs,
            tests: self.tests_attr.unwrap_or(self.counted_tests),
            failures: self.failures_attr.unwrap_or(self.counted_failures),
            errors: self.errors_attr.unwrap_or(self.counted_errors),
            skipped: self.skipped_attr.unwrap_or(self.counted_skipped),
            xml_path: xml_path.to_string(),
        }
    }
}

fn parse_junit_suites_from_xml(xml: &str, xml_path: &str, default_stem: &str) -> Vec<JunitSuiteTiming> {
    let mut suites = Vec::new();
    let mut current: Option<ActiveSuite> = None;

    let bytes = xml.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_lt) = xml[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;
        let tail = &xml[lt..];

        if tail.starts_with("<!--") {
            if let Some(end) = tail.find("-->") {
                pos = lt + end + 3;
                continue;
            }
            break;
        }
        if tail.starts_with("<![CDATA[") {
            if let Some(end) = tail.find("]]>") {
                pos = lt + end + 3;
                continue;
            }
            break;
        }
        if tail.starts_with("<?") {
            if let Some(end) = tail.find("?>") {
                pos = lt + end + 2;
                continue;
            }
            break;
        }
        if tail.starts_with("<!") {
            if let Some(end_gt) = find_tag_close(bytes, lt + 2) {
                pos = end_gt + 1;
                continue;
            }
            break;
        }

        let Some(end_gt) = find_tag_close(bytes, lt + 1) else {
            break;
        };
        let raw_inside = &xml[lt + 1..end_gt];
        pos = end_gt + 1;

        let Some(tag) = parse_xml_tag(raw_inside) else {
            continue;
        };

        match tag.name.as_str() {
            "testsuite" if !tag.is_closing => {
                let suite_name = tag.attrs.get("name").cloned().unwrap_or_default();
                let hostname = tag.attrs.get("hostname").cloned().unwrap_or_default();
                let timestamp = tag.attrs.get("timestamp").cloned().unwrap_or_default();
                let timestamp_epoch_ms = parse_junit_timestamp_ms(&timestamp);
                let time_secs = tag
                    .attrs
                    .get("time")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let suite = ActiveSuite {
                    suite_name,
                    fallback_classname: None,
                    hostname,
                    timestamp,
                    timestamp_epoch_ms,
                    time_secs,
                    tests_attr: tag.attrs.get("tests").and_then(|v| v.parse::<u64>().ok()),
                    failures_attr: tag.attrs.get("failures").and_then(|v| v.parse::<u64>().ok()),
                    errors_attr: tag.attrs.get("errors").and_then(|v| v.parse::<u64>().ok()),
                    skipped_attr: tag.attrs.get("skipped").and_then(|v| v.parse::<u64>().ok()),
                    counted_tests: 0,
                    counted_failures: 0,
                    counted_errors: 0,
                    counted_skipped: 0,
                };
                if tag.is_self_closing {
                    suites.push(suite.finish(xml_path, default_stem));
                } else {
                    current = Some(suite);
                }
            }
            "testsuite" if tag.is_closing => {
                if let Some(suite) = current.take() {
                    suites.push(suite.finish(xml_path, default_stem));
                }
            }
            "testcase" if !tag.is_closing => {
                if let Some(suite) = current.as_mut() {
                    suite.counted_tests += 1;
                    if suite.fallback_classname.is_none() {
                        if let Some(cls) = tag.attrs.get("classname").filter(|s| !s.is_empty()) {
                            suite.fallback_classname = Some(cls.clone());
                        }
                    }
                }
            }
            "failure" if !tag.is_closing => {
                if let Some(suite) = current.as_mut() {
                    suite.counted_failures += 1;
                }
            }
            "error" if !tag.is_closing => {
                if let Some(suite) = current.as_mut() {
                    suite.counted_errors += 1;
                }
            }
            "skipped" if !tag.is_closing => {
                if let Some(suite) = current.as_mut() {
                    suite.counted_skipped += 1;
                }
            }
            _ => {}
        }
    }

    if let Some(suite) = current.take() {
        suites.push(suite.finish(xml_path, default_stem));
    }

    suites
}

/// Recursively scan `xml_dir` for JUnit `TEST-*.xml` reports and reconstruct the execution
/// order on a single JVM fork (or filtered by `hostname_filter`) sorted by timestamp.
pub fn reconstruct_junit_execution_order(
    xml_dir: &Path,
    hostname_filter: Option<&str>,
) -> Result<ReplayForkPlan> {
    if !xml_dir.exists() {
        bail!("JUnit XML directory does not exist: {}", xml_dir.display());
    }

    let mut xml_files = Vec::new();
    for entry in WalkDir::new(xml_dir).follow_links(false) {
        let entry = entry.with_context(|| format!("failed walking {}", xml_dir.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name.starts_with("TEST-") && name.ends_with(".xml") {
            xml_files.push(entry.into_path());
        }
    }
    xml_files.sort();

    let mut all_suites = Vec::new();
    for path in xml_files {
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let rel = path
            .strip_prefix(xml_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.strip_prefix("TEST-").unwrap_or(s))
            .unwrap_or_default();
        all_suites.extend(parse_junit_suites_from_xml(&raw, &rel, stem));
    }

    let available_hostnames: Vec<String> = all_suites
        .iter()
        .map(|s| s.hostname.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let selected_hostname = if let Some(filter) = hostname_filter.filter(|h| !h.trim().is_empty()) {
        Some(filter.trim().to_string())
    } else {
        let mut failing_hosts: Vec<(&JunitSuiteTiming, &str)> = all_suites
            .iter()
            .filter(|s| (s.failures > 0 || s.errors > 0) && !s.hostname.trim().is_empty())
            .map(|s| (s, s.hostname.trim()))
            .collect();
        failing_hosts.sort_by(|(a, ha), (b, hb)| {
            (
                a.timestamp_epoch_ms.unwrap_or(i64::MAX),
                &a.timestamp,
                ha,
                &a.class_name,
            )
                .cmp(&(
                    b.timestamp_epoch_ms.unwrap_or(i64::MAX),
                    &b.timestamp,
                    hb,
                    &b.class_name,
                ))
        });

        if let Some((_, host)) = failing_hosts.first() {
            Some((*host).to_string())
        } else {
            available_hostnames.first().cloned()
        }
    };

    let mut suites: Vec<JunitSuiteTiming> = match &selected_hostname {
        Some(host) => all_suites
            .into_iter()
            .filter(|s| s.hostname.trim() == host)
            .collect(),
        None => all_suites,
    };

    suites.sort_by(|a, b| {
        (
            a.timestamp_epoch_ms.unwrap_or(i64::MAX),
            &a.timestamp,
            &a.class_name,
            &a.xml_path,
        )
            .cmp(&(
                b.timestamp_epoch_ms.unwrap_or(i64::MAX),
                &b.timestamp,
                &b.class_name,
                &b.xml_path,
            ))
    });

    let mut seen_classes = BTreeSet::new();
    let mut ordered_classes = Vec::new();
    let mut seen_failing = BTreeSet::new();
    let mut failing_classes = Vec::new();

    for s in &suites {
        if !s.class_name.is_empty() && seen_classes.insert(s.class_name.clone()) {
            ordered_classes.push(s.class_name.clone());
        }
        if (s.failures > 0 || s.errors > 0)
            && !s.class_name.is_empty()
            && seen_failing.insert(s.class_name.clone())
        {
            failing_classes.push(s.class_name.clone());
        }
    }

    let target_string = ordered_classes.join(" ");

    Ok(ReplayForkPlan {
        xml_dir: xml_dir.display().to_string(),
        selected_hostname,
        available_hostnames,
        suites,
        ordered_classes,
        failing_classes,
        target_string,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn reconstructs_execution_order_for_failing_fork_across_multiple_hosts() {
        let dir = tempdir().unwrap();
        let sub_a = dir.path().join("fork-a");
        let sub_b = dir.path().join("fork-b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();

        // Host worker-1: passes
        fs::write(
            sub_a.join("TEST-com.example.AlphaTest.xml"),
            r#"<testsuite name="com.example.AlphaTest" tests="2" failures="0" errors="0" time="0.12" timestamp="2026-12-09T10:00:01" hostname="worker-1">
  <testcase name="ok" classname="com.example.AlphaTest" time="0.12"/>
</testsuite>"#,
        )
        .unwrap();

        // Host worker-2: runs PolluterTest -> VictimTest -> LaterTest, with VictimTest failing.
        fs::write(
            sub_b.join("TEST-com.example.VictimTest.xml"),
            r#"<testsuite name="com.example.VictimTest" tests="1" failures="1" errors="0" time="0.05" timestamp="2026-12-09T10:00:05.250Z" hostname="worker-2">
  <testcase name="testIsolated" classname="com.example.VictimTest" time="0.05"><failure message="dirty static"/></testcase>
</testsuite>"#,
        )
        .unwrap();

        fs::write(
            sub_b.join("TEST-com.example.PolluterTest.xml"),
            r#"<testsuite name="com.example.PolluterTest" tests="1" failures="0" errors="0" time="0.20" timestamp="2026-12-09T10:00:02.100Z" hostname="worker-2">
  <testcase name="testMutate" classname="com.example.PolluterTest" time="0.20"/>
</testsuite>"#,
        )
        .unwrap();

        // Suite without `name` falls back to `<testcase classname="...">`.
        fs::write(
            sub_b.join("TEST-fallback.xml"),
            r#"<testsuite tests="1" failures="0" errors="0" time="0.01" timestamp="2026-12-09T10:00:06" hostname="worker-2">
  <testcase name="testLast" classname="com.example.LaterTest" time="0.01"/>
</testsuite>"#,
        )
        .unwrap();

        // Automatic hostname selection picks worker-2 (the failing fork).
        let plan = reconstruct_junit_execution_order(dir.path(), None).unwrap();
        assert_eq!(
            plan.available_hostnames,
            vec!["worker-1".to_string(), "worker-2".to_string()]
        );
        assert_eq!(plan.selected_hostname.as_deref(), Some("worker-2"));
        assert_eq!(
            plan.ordered_classes,
            vec![
                "com.example.PolluterTest".to_string(),
                "com.example.VictimTest".to_string(),
                "com.example.LaterTest".to_string(),
            ]
        );
        assert_eq!(
            plan.failing_classes,
            vec!["com.example.VictimTest".to_string()]
        );
        assert_eq!(
            plan.target_string,
            "com.example.PolluterTest com.example.VictimTest com.example.LaterTest"
        );

        // Explicit hostname filter selects worker-1.
        let host1_plan = reconstruct_junit_execution_order(dir.path(), Some("worker-1")).unwrap();
        assert_eq!(host1_plan.selected_hostname.as_deref(), Some("worker-1"));
        assert_eq!(
            host1_plan.ordered_classes,
            vec!["com.example.AlphaTest".to_string()]
        );
        assert!(host1_plan.failing_classes.is_empty());
    }
}
