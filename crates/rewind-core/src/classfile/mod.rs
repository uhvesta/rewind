//! Pure-Rust JVM `.class` bytecode parser, classpath scanner, CHA summary,
//! crash-trace slicer, static concurrency detectors, and Gradle static auditor.

pub mod cha_summary;
pub mod detectors;
pub mod gradle_static;
pub mod parser;
pub mod slicer;
pub mod zip_scan;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BytecodeAuditReport {
    pub classes_scanned: usize,
    pub classpath_sha256: String,
    pub summary_methods: usize,
    pub effectively_final_fields: usize,
    pub summary_written_to: Option<String>,
    pub concurrency_findings: Vec<detectors::ConcurrencyFinding>,
    pub gradle_report: Option<gradle_static::GradleStaticAuditReport>,
    /// Class files found on the classpath that could not be parsed (bad magic, truncated,
    /// unsupported major version). They were not analysed.
    #[serde(default)]
    pub parse_failures: Vec<zip_scan::InvalidClassFile>,
    /// Notes from the concurrency detectors about work they could not finish (a lock-order
    /// analysis budget exhausted, methods whose bytecode could not be decoded and were skipped).
    #[serde(default)]
    pub analysis_notes: Vec<String>,
    /// `true` when some class files could not be analysed (`parse_failures` non-empty) or the
    /// detectors left work unfinished (`analysis_notes` non-empty): a finding-free report is
    /// then not a clean verdict for the whole classpath.
    #[serde(default)]
    pub incomplete: bool,
}

/// Scan `entries` (directories and JARs), parse all `.class` files, build a CHA summary
/// (optionally writing it to `write_summary_to`), run static concurrency detectors, and
/// optionally run the zero-execution Gradle static bytecode auditor.
pub fn audit_classpath(
    entries: &[PathBuf],
    gradle_mode: bool,
    target_java_release: Option<u16>,
    write_summary_to: Option<&Path>,
) -> Result<BytecodeAuditReport> {
    zip_scan::validate_classpath_entries(entries)?;
    let scan = zip_scan::scan_classpath_with_release(entries, target_java_release)?;

    let mut classes = Vec::with_capacity(scan.classes.len());
    let mut origins = Vec::with_capacity(scan.classes.len());
    let mut parse_failures = scan.invalid_classes.clone();
    for loaded in &scan.classes {
        match parser::parse_class(&loaded.bytes) {
            Ok(cv) => {
                if let Some(expected) = loaded.expected_internal_name.as_deref() {
                    if cv.this_class.as_ref() != expected {
                        parse_failures.push(zip_scan::InvalidClassFile {
                            origin: loaded.source_origin.clone(),
                            reason: format!(
                                "class file this_class '{}' does not match classpath resource name '{expected}'",
                                cv.this_class
                            ),
                        });
                        continue;
                    }
                }
                classes.push(cv);
                origins.push(loaded.source_origin.clone());
            }
            Err(err) => parse_failures.push(zip_scan::InvalidClassFile {
                origin: loaded.source_origin.clone(),
                reason: format!("{err:#}"),
            }),
        }
    }
    if classes.is_empty() {
        let roots: Vec<String> = entries.iter().map(|p| p.display().to_string()).collect();
        let failures = if parse_failures.is_empty() {
            String::new()
        } else {
            let first = &parse_failures[0];
            format!(
                "; {} class file(s) failed to parse (first: {}: {})",
                parse_failures.len(),
                first.origin,
                first.reason
            )
        };
        anyhow::bail!(
            "no classes analysed in {}{failures}; nothing to audit (build the project first or point --classpath at compiled classes)",
            roots.join(", ")
        );
    }

    let summary = cha_summary::compute_classpath_summary(&classes, scan.classpath_sha256)?;

    let summary_written_to = if let Some(dest) = write_summary_to {
        let target = if dest.is_dir() {
            dest.join("class-summary-v1.bin")
        } else {
            dest.to_path_buf()
        };
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        cha_summary::write_summary_file(&summary, &target)?;
        Some(target.display().to_string())
    } else {
        None
    };

    let (concurrency_findings, mut analysis_notes) =
        detectors::run_concurrency_detectors_with_summary(&classes, Some(&summary))?;
    analysis_notes.extend(scan.scan_notes.iter().cloned());

    let gradle_report = if gradle_mode {
        let mut report =
            gradle_static::audit_gradle_classes_with_summary(&classes, &origins, Some(&summary))?;
        report.scanned_roots = entries.iter().map(|p| p.display().to_string()).collect();
        Some(report)
    } else {
        None
    };

    Ok(BytecodeAuditReport {
        classes_scanned: classes.len(),
        classpath_sha256: format!("sha256:{}", hex::encode(scan.classpath_sha256)),
        summary_methods: summary.methods.len(),
        effectively_final_fields: summary.effectively_final_fields.len(),
        summary_written_to,
        concurrency_findings,
        gradle_report,
        incomplete: !parse_failures.is_empty() || !analysis_notes.is_empty() || scan.incomplete,
        parse_failures,
        analysis_notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn minimal_class_bytes(internal_name: &str) -> Vec<u8> {
        let super_name = "java/lang/Object";
        let mut out = Vec::new();
        out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&61u16.to_be_bytes());
        out.extend_from_slice(&5u16.to_be_bytes()); // cp_count = 5 (1..=4)
        // #1 Utf8 this_class
        out.push(1);
        out.extend_from_slice(&(internal_name.len() as u16).to_be_bytes());
        out.extend_from_slice(internal_name.as_bytes());
        // #2 Class #1
        out.push(7);
        out.extend_from_slice(&1u16.to_be_bytes());
        // #3 Utf8 super_class
        out.push(1);
        out.extend_from_slice(&(super_name.len() as u16).to_be_bytes());
        out.extend_from_slice(super_name.as_bytes());
        // #4 Class #3
        out.push(7);
        out.extend_from_slice(&3u16.to_be_bytes());

        out.extend_from_slice(&0x0021u16.to_be_bytes());
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // interfaces
        out.extend_from_slice(&0u16.to_be_bytes()); // fields
        out.extend_from_slice(&0u16.to_be_bytes()); // methods
        out.extend_from_slice(&0u16.to_be_bytes()); // attributes
        out
    }

    #[test]
    fn audit_classpath_writes_summary_and_supports_gradle_mode() {
        let dir = tempdir().expect("tempdir");
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/acme")).unwrap();
        fs::write(
            classes_dir.join("com/acme/Plain.class"),
            minimal_class_bytes("com/acme/Plain"),
        )
        .unwrap();

        let summary_path = dir.path().join(".rewind/class-summary-v1.bin");
        let report = audit_classpath(
            &[classes_dir.clone()],
            false,
            Some(17),
            Some(&summary_path),
        )
        .expect("audit_classpath without gradle_mode");

        assert_eq!(report.classes_scanned, 1);
        assert!(report.classpath_sha256.starts_with("sha256:"));
        assert!(summary_path.is_file());
        assert_eq!(
            report.summary_written_to.as_deref(),
            Some(summary_path.to_string_lossy().as_ref())
        );
        assert!(report.gradle_report.is_none());

        let gradle_report =
            audit_classpath(&[classes_dir], true, None, None).expect("audit_classpath gradle_mode");
        assert!(gradle_report.gradle_report.is_some());
        let json = serde_json::to_string(&gradle_report).expect("serialize report");
        let roundtrip: BytecodeAuditReport =
            serde_json::from_str(&json).expect("deserialize report");
        assert_eq!(roundtrip, gradle_report);
    }

    #[test]
    fn audit_classpath_refuses_empty_missing_and_reports_parse_failures() {
        let dir = tempdir().expect("tempdir");
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/acme")).unwrap();

        // Empty directory: nothing analysed is an error, not a clean report.
        let err = audit_classpath(&[classes_dir.clone()], false, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no classes analysed"), "{err}");

        // Missing entry: error naming the path.
        let missing = dir.path().join("does/not/exist");
        let err = audit_classpath(&[missing.clone()], false, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&missing.display().to_string()), "{err}");

        // Only unparsable classes: still an error, mentioning the parse failure.
        let garbage = classes_dir.join("com/acme/Garbage.class");
        fs::write(&garbage, b"\x00\x01garbage").unwrap();
        let err = audit_classpath(&[classes_dir.clone()], false, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse") && err.contains("Garbage.class"), "{err}");

        // One good class + one garbage: analysed, but incomplete with the failure listed.
        let plain = classes_dir.join("com/acme/Plain.class");
        fs::write(&plain, minimal_class_bytes("com/acme/Plain")).unwrap();
        let report = audit_classpath(&[classes_dir.clone()], false, None, None).unwrap();
        assert_eq!(report.classes_scanned, 1);
        assert!(report.incomplete);
        assert_eq!(report.parse_failures.len(), 1);
        assert!(report.parse_failures[0].origin.ends_with("Garbage.class"));
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["parseFailures"][0]["reason"].is_string());

        // A single loose .class file is analysed like its directory.
        let single = audit_classpath(&[plain], false, None, None).unwrap();
        assert_eq!(single.classes_scanned, 1);
        assert!(!single.incomplete);
    }

    #[test]
    fn ad_stat_09_audit_classpath_ignores_uppercase_class_in_dir_but_allows_loose_class() {
        let dir = tempdir().expect("tempdir");
        let upper_dir = dir.path().join("upper_classes");
        let lower_dir = dir.path().join("lower_classes");
        fs::create_dir_all(upper_dir.join("com/acme")).unwrap();
        fs::create_dir_all(lower_dir.join("com/acme")).unwrap();

        // Directory with only `Plain.CLASS` yields no classes.
        let upper_only = upper_dir.join("com/acme/Plain.CLASS");
        fs::write(&upper_only, b"not-a-valid-class").unwrap();
        let err = audit_classpath(std::slice::from_ref(&upper_dir), false, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no classes analysed"), "{err}");

        // Coexisting `Extra.CLASS` (same dir) and `upper_dir/Plain.CLASS` (earlier entry)
        // never shadow or corrupt `Plain.class`.
        fs::write(lower_dir.join("com/acme/Extra.CLASS"), b"not-a-valid-class").unwrap();
        fs::write(
            lower_dir.join("com/acme/Plain.class"),
            minimal_class_bytes("com/acme/Plain"),
        )
        .unwrap();
        let report = audit_classpath(&[upper_dir, lower_dir], false, None, None).unwrap();
        assert_eq!(report.classes_scanned, 1);
        assert!(!report.incomplete);
        assert!(report.parse_failures.is_empty());

        // Explicit loose `.CLASS` entry remains accepted.
        let loose_upper = dir.path().join("Loose.CLASS");
        fs::write(&loose_upper, minimal_class_bytes("com/acme/Loose")).unwrap();
        let loose_report = audit_classpath(&[loose_upper], false, None, None).unwrap();
        assert_eq!(loose_report.classes_scanned, 1);
        assert!(!loose_report.incomplete);
    }

    #[test]
    fn ae_stat_10_audit_classpath_reports_mismatched_this_class_and_marks_incomplete() {
        let dir = tempdir().expect("tempdir");
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/acme")).unwrap();
        fs::write(
            classes_dir.join("com/acme/Plain.class"),
            minimal_class_bytes("com/acme/Plain"),
        )
        .unwrap();
        fs::write(
            classes_dir.join("com/acme/Wrong.class"),
            minimal_class_bytes("com/evil/Impostor"),
        )
        .unwrap();

        let report = audit_classpath(&[classes_dir], false, None, None).unwrap();
        assert_eq!(report.classes_scanned, 1);
        assert!(report.incomplete);
        assert_eq!(report.parse_failures.len(), 1);
        assert!(report.parse_failures[0].origin.ends_with("Wrong.class"));
        assert!(report.parse_failures[0].reason.contains("com/evil/Impostor"));
        assert!(report.parse_failures[0].reason.contains("com/acme/Wrong"));

        // Loose .class file with arbitrary filename still succeeds cleanly.
        let loose = dir.path().join("Arbitrary.class");
        fs::write(&loose, minimal_class_bytes("com/acme/Arbitrary")).unwrap();
        let loose_report = audit_classpath(&[loose], false, None, None).unwrap();
        assert_eq!(loose_report.classes_scanned, 1);
        assert!(!loose_report.incomplete);
    }

    #[test]
    fn af_stat_08_audit_classpath_suppresses_shadowed_widget_when_winner_is_truncated() {
        let dir = tempdir().expect("tempdir");
        let first_dir = dir.path().join("first");
        let second_dir = dir.path().join("second");
        fs::create_dir_all(first_dir.join("p")).unwrap();
        fs::create_dir_all(second_dir.join("p")).unwrap();

        fs::write(first_dir.join("p/Widget.class"), b"\xCA\xFE\xBA\xBE\x00").unwrap();
        fs::write(
            second_dir.join("p/Widget.class"),
            minimal_class_bytes("p/Widget"),
        )
        .unwrap();

        // Only Widget exists -> shadowed copy must not satisfy analysis.
        let only_widget_err = audit_classpath(&[first_dir.clone(), second_dir.clone()], false, None, None)
            .unwrap_err()
            .to_string();
        assert!(only_widget_err.contains("no classes analysed"), "{only_widget_err}");
        assert!(only_widget_err.contains("Widget.class"), "{only_widget_err}");

        // With another valid class present, Widget is NOT analyzed from second_dir and incomplete=true.
        fs::write(
            second_dir.join("p/Helper.class"),
            minimal_class_bytes("p/Helper"),
        )
        .unwrap();
        let report = audit_classpath(&[first_dir, second_dir], false, None, None).unwrap();
        assert_eq!(report.classes_scanned, 1);
        assert!(report.incomplete);
        assert_eq!(report.parse_failures.len(), 1);
        assert!(report.parse_failures[0].origin.ends_with("Widget.class"));
    }
}
