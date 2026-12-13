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
    let scan = zip_scan::scan_classpath_with_release(entries, target_java_release)?;

    let mut classes = Vec::with_capacity(scan.classes.len());
    let mut origins = Vec::with_capacity(scan.classes.len());
    for loaded in &scan.classes {
        if let Ok(cv) = parser::parse_class(&loaded.bytes) {
            classes.push(cv);
            origins.push(loaded.source_origin.clone());
        }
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

    let concurrency_findings = detectors::run_concurrency_detectors(&classes)?;

    let gradle_report = if gradle_mode {
        let mut report = gradle_static::audit_gradle_classes(&classes, &origins)?;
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
}
