//! Incremental baseline diffing (`--baseline prev_report.json`) for CI PR gating.

use crate::model::{BaselineSummary, CdcReport, Finding, Severity};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BaselineError {
    #[error("failed to read baseline report `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse baseline report JSON `{path}`: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "baseline report `{path}` targets top_module `{baseline_top}`, which does not match design top_module `{current_top}`"
    )]
    TopMismatch {
        path: String,
        baseline_top: String,
        current_top: String,
    },
}

fn is_confirmed_violation(f: &Finding) -> bool {
    if f.severity != Severity::Error {
        return false;
    }
    match f.engine.as_str() {
        "formal" => !f.detail.contains(" inconclusive ("),
        "dynamic" => f.code != "CDC-DYN",
        "structural" if f.code == "CDC-006" => false,
        _ => true,
    }
}

fn baseline_rank(f: &Finding) -> u8 {
    if is_confirmed_violation(f) {
        4
    } else {
        match f.severity {
            Severity::Error => 3,
            Severity::Warning => 2,
            Severity::Info => 1,
        }
    }
}

pub struct BaselineFilter {
    path_label: String,
    top_module: String,
    known_fingerprints: HashMap<String, u8>,
}

impl BaselineFilter {
    pub fn load(path: &Path) -> Result<Self, BaselineError> {
        let raw = fs::read_to_string(path).map_err(|source| BaselineError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let report: CdcReport =
            serde_json::from_str(&raw).map_err(|source| BaselineError::Json {
                path: path.display().to_string(),
                source,
            })?;
        let mut known: HashMap<String, u8> = HashMap::new();
        for f in report.findings.iter().chain(report.carried_over.iter()) {
            let entry = known.entry(f.fingerprint()).or_insert(0);
            *entry = (*entry).max(baseline_rank(f));
        }
        Ok(Self {
            path_label: path.display().to_string(),
            top_module: report.top_module,
            known_fingerprints: known,
        })
    }

    pub fn top_module(&self) -> &str {
        &self.top_module
    }

    pub fn check_top_module(&self, current_top: &str) -> Result<(), BaselineError> {
        if self.top_module == current_top {
            Ok(())
        } else {
            Err(BaselineError::TopMismatch {
                path: self.path_label.clone(),
                baseline_top: self.top_module.clone(),
                current_top: current_top.to_string(),
            })
        }
    }

    /// Partition `active` findings into `(new_findings, carried_over, summary)`.
    /// Escalations (e.g. a prior formal timeout warning becoming a confirmed counterexample or
    /// dynamic violation at the same location) are reported as new findings.
    pub fn diff(
        &self,
        current_top: &str,
        active: Vec<Finding>,
    ) -> Result<(Vec<Finding>, Vec<Finding>, BaselineSummary), BaselineError> {
        self.check_top_module(current_top)?;
        let mut new_findings = Vec::new();
        let mut carried_over = Vec::new();
        let mut current_fps = HashSet::new();

        for f in active {
            let fp = f.fingerprint();
            current_fps.insert(fp.clone());
            if self
                .known_fingerprints
                .get(&fp)
                .is_some_and(|&prev_rank| baseline_rank(&f) <= prev_rank)
            {
                carried_over.push(f);
            } else {
                new_findings.push(f);
            }
        }

        let resolved_count = self
            .known_fingerprints
            .keys()
            .filter(|fp| !current_fps.contains(*fp))
            .count();

        let summary = BaselineSummary {
            baseline_path: self.path_label.clone(),
            new_count: new_findings.len(),
            carried_over_count: carried_over.len(),
            resolved_count,
        };

        Ok((new_findings, carried_over, summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EngineStatus, RunProfile, Verdict};
    use std::collections::BTreeMap;

    fn sample_engines() -> BTreeMap<String, EngineStatus> {
        BTreeMap::from([
            ("structural".into(), EngineStatus::Fail),
            ("formal".into(), EngineStatus::Skip),
            ("dynamic".into(), EngineStatus::Skip),
        ])
    }

    #[test]
    fn baseline_diff_distinguishes_pipe_containing_escaped_signal_names() {
        let mk_finding = |source: Option<&str>, sink: &str| {
            Finding::structural(
                Severity::Error,
                "CDC-001",
                Some("clk_a".into()),
                Some("clk_b".into()),
                source.map(str::to_string),
                sink,
                "missing synchronizer",
                None,
            )
        };
        let old_f = mk_finding(Some("a|b"), "c");
        let new_f = mk_finding(Some("a"), "b|c");
        assert_ne!(old_f.fingerprint(), new_f.fingerprint());
        assert_ne!(
            mk_finding(None, "c").fingerprint(),
            mk_finding(Some(""), "c").fingerprint()
        );

        let tmp = tempfile::tempdir().unwrap();
        let base_path = tmp.path().join("prev.json");
        let prev_rep = CdcReport {
            schema_version: "0.2".into(),
            top_module: "top".into(),
            profile: RunProfile::Engineer,
            verdict: Verdict::Fail,
            reason: "prev".into(),
            engines: sample_engines(),
            findings: vec![old_f],
            suppressed: Vec::new(),
            carried_over: Vec::new(),
            baseline: None,
            formal: None,
            dynamic: None,
            metrics: BTreeMap::new(),
        };
        fs::write(&base_path, serde_json::to_string(&prev_rep).unwrap()).unwrap();

        let filter = BaselineFilter::load(&base_path).unwrap();
        let (new_findings, carried_over, summary) = filter.diff("top", vec![new_f]).unwrap();
        assert_eq!(new_findings.len(), 1);
        assert_eq!(new_findings[0].source.as_deref(), Some("a"));
        assert_eq!(new_findings[0].sink, "b|c");
        assert!(carried_over.is_empty());
        assert_eq!(summary.new_count, 1);
        assert_eq!(summary.carried_over_count, 0);
        assert_eq!(summary.resolved_count, 1);
    }

    #[test]
    fn baseline_loads_minimal_v0_1_and_v0_2_reports_and_rejects_incomplete_v0_2() {
        let tmp = tempfile::tempdir().unwrap();
        let f = Finding::structural(
            Severity::Error,
            "CDC-001",
            Some("clk_a".into()),
            Some("clk_b".into()),
            Some("src_q".into()),
            "dst_q",
            "missing synchronizer",
            None,
        );

        for (label, raw_json, should_pass) in [
            (
                "minimal_v0_1_without_profile_or_reason",
                r#"{
                    "schema_version": "0.1",
                    "top_module": "top",
                    "verdict": "fail",
                    "engines": { "structural": "fail", "formal": "skip", "dynamic": "skip" },
                    "findings": [{
                        "engine": "structural",
                        "severity": "error",
                        "code": "CDC-001",
                        "src_domain": "clk_a",
                        "dst_domain": "clk_b",
                        "source": "src_q",
                        "sink": "dst_q",
                        "detail": "missing synchronizer"
                    }],
                    "metrics": {}
                }"#,
                true,
            ),
            (
                "minimal_v0_2_with_profile_and_reason",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "profile": "engineer",
                    "verdict": "fail",
                    "reason": "1 error",
                    "engines": { "structural": "fail", "formal": "skip", "dynamic": "skip" },
                    "findings": [{
                        "engine": "structural",
                        "severity": "error",
                        "code": "CDC-001",
                        "src_domain": "clk_a",
                        "dst_domain": "clk_b",
                        "source": "src_q",
                        "sink": "dst_q",
                        "detail": "missing synchronizer"
                    }],
                    "metrics": {}
                }"#,
                true,
            ),
            (
                "v0_2_missing_profile_rejected",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "verdict": "fail",
                    "reason": "1 error",
                    "engines": { "structural": "fail", "formal": "skip", "dynamic": "skip" },
                    "findings": [],
                    "metrics": {}
                }"#,
                false,
            ),
            (
                "v0_2_missing_reason_rejected",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "profile": "engineer",
                    "verdict": "fail",
                    "engines": { "structural": "fail", "formal": "skip", "dynamic": "skip" },
                    "findings": [],
                    "metrics": {}
                }"#,
                false,
            ),
            (
                "empty_engines_map_rejected",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "profile": "engineer",
                    "verdict": "fail",
                    "reason": "1 error",
                    "engines": {},
                    "findings": [],
                    "metrics": {}
                }"#,
                false,
            ),
            (
                "unknown_engine_key_rejected",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "profile": "engineer",
                    "verdict": "fail",
                    "reason": "1 error",
                    "engines": { "structural": "fail", "formal": "skip", "dynamic": "skip", "extra": "pass" },
                    "findings": [],
                    "metrics": {}
                }"#,
                false,
            ),
            (
                "structural_timeout_status_rejected",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "profile": "engineer",
                    "verdict": "fail",
                    "reason": "1 error",
                    "engines": { "structural": "timeout", "formal": "skip", "dynamic": "skip" },
                    "findings": [],
                    "metrics": {}
                }"#,
                false,
            ),
            (
                "dynamic_bounded_pass_status_rejected",
                r#"{
                    "schema_version": "0.2",
                    "top_module": "top",
                    "profile": "engineer",
                    "verdict": "fail",
                    "reason": "1 error",
                    "engines": { "structural": "fail", "formal": "skip", "dynamic": "bounded_pass" },
                    "findings": [],
                    "metrics": {}
                }"#,
                false,
            ),
        ] {
            let p = tmp.path().join(format!("{label}.json"));
            fs::write(&p, raw_json).unwrap();
            let res = BaselineFilter::load(&p);
            assert_eq!(
                res.is_ok(),
                should_pass,
                "{label}: {}",
                res.err().map(|e| e.to_string()).unwrap_or_default()
            );
            if let Ok(filter) = res {
                let (new_f, carried, summary) = filter.diff("top", vec![f.clone()]).unwrap();
                assert!(new_f.is_empty(), "{label}");
                assert_eq!(carried.len(), 1, "{label}");
                assert_eq!(summary.carried_over_count, 1, "{label}");
                assert!(
                    matches!(
                        filter.diff("other_top", vec![f.clone()]),
                        Err(BaselineError::TopMismatch { .. })
                    ),
                    "{label}: expected TopMismatch on different top_module"
                );
            }
        }
    }
}
