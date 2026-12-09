//! Expectation matching for one `(case, profile)` run (see `corpus/SCHEMA.md` §Matching).

use super::{Case, CaseKind, DynamicExpect, FormalExpect, OriginType, PlanExpect, RuleRequirement};
use crate::dynamic::{DynamicOutcome, DynamicSummary};
use crate::eda::runner::vcd_has_timestamps;
use crate::formal::{FormalOutcome, FormalSummary, ObligationKind};
use crate::model::{CdcPlan, CdcReport, Finding, RunProfile, Severity, Verdict};
use globset::{Glob, GlobMatcher};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct MatchResult {
    /// Hard mismatches (case fails).
    pub problems: Vec<String>,
    /// Error-level rule codes outside `require ∪ allow` (buggy precision metric).
    pub unexpected_errors: BTreeSet<String>,
    /// Required rule families that were satisfied.
    pub satisfied: Vec<String>,
}

impl MatchResult {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

pub fn severity_rank(s: Severity) -> u8 {
    match s {
        Severity::Error => 3,
        Severity::Warning => 2,
        Severity::Info => 1,
    }
}

fn parse_sev(s: &str) -> Option<u8> {
    match s.to_ascii_lowercase().as_str() {
        "error" => Some(3),
        "warning" => Some(2),
        "info" => Some(1),
        _ => None,
    }
}

pub fn verdict_str(v: Verdict) -> &'static str {
    match v {
        Verdict::Pass => "pass",
        Verdict::Fail => "fail",
        Verdict::Inconclusive => "inconclusive",
        Verdict::Error => "error",
    }
}

fn family(rule: &str) -> impl Iterator<Item = &str> {
    rule.split('|').map(str::trim).filter(|s| !s.is_empty())
}

/// Rule-code pattern match: exact ID, `*`, or a trailing-`*` prefix glob (`SETUP-*`).
fn code_matches(pat: &str, code: &str) -> bool {
    match pat.strip_suffix('*') {
        Some(prefix) => code.starts_with(prefix),
        None => pat == code,
    }
}

fn code_in(list: &[String], code: &str) -> bool {
    list.iter()
        .any(|r| family(r).any(|p| code_matches(p, code)))
}

fn code_in_exact(list: &[&str], code: &str) -> bool {
    list.iter()
        .any(|r| family(r).any(|p| !p.contains('*') && p == code))
}

fn finding_matches(f: &Finding, req: &RuleRequirement, sink_matcher: Option<&GlobMatcher>) -> bool {
    if !family(&req.rule).any(|p| p == f.code.as_str()) {
        return false;
    }
    let Some(min_sev) = parse_sev(&req.severity) else {
        return false;
    };
    if severity_rank(f.severity) < min_sev {
        return false;
    }
    if let Some(m) = sink_matcher {
        let src_ok = f.source.as_deref().map(|s| m.is_match(s)).unwrap_or(false);
        if !m.is_match(&f.sink) && !src_ok {
            return false;
        }
    }
    if let Some(ref d) = req.src_domain {
        if f.src_domain.as_deref() != Some(d.as_str()) {
            return false;
        }
    }
    if let Some(ref d) = req.dst_domain {
        if f.dst_domain.as_deref() != Some(d.as_str()) {
            return false;
        }
    }
    true
}

fn check_plan(pe: &PlanExpect, plan: &CdcPlan, out: &mut Vec<String>) {
    let gray = plan
        .sync_buses
        .iter()
        .filter(|b| b.structural_gray_hint)
        .count();
    let mut chk = |name: &str, ok: bool, actual: usize| {
        if !ok {
            out.push(format!("plan.{name} not satisfied (actual {actual})"));
        }
    };
    if let Some(v) = pe.min_sync_chains {
        chk(
            "min_sync_chains",
            plan.sync_chains.len() >= v,
            plan.sync_chains.len(),
        );
    }
    if let Some(v) = pe.min_gray_buses {
        chk("min_gray_buses", gray >= v, gray);
    }
    if let Some(v) = pe.max_gray_buses {
        chk("max_gray_buses", gray <= v, gray);
    }
    if let Some(v) = pe.min_payloads {
        chk(
            "min_payloads",
            plan.payload_crossings.len() >= v,
            plan.payload_crossings.len(),
        );
    }
    if let Some(v) = pe.min_reconvergences {
        chk(
            "min_reconvergences",
            plan.reconvergences.len() >= v,
            plan.reconvergences.len(),
        );
    }
    if let Some(v) = pe.max_unclassified {
        chk(
            "max_unclassified",
            plan.unclassified_crossings.len() <= v,
            plan.unclassified_crossings.len(),
        );
    }
}

/// Precision is a hard requirement for self-written, mutant and project cases; external cases
/// only contribute to an aggregate precision metric.
pub fn strict_precision_origin(origin: OriginType) -> bool {
    origin != OriginType::External
}

pub fn strict_precision(case: &Case) -> bool {
    strict_precision_origin(case.spec.origin.kind)
}

pub fn match_case(
    case: &Case,
    profile: RunProfile,
    report: &CdcReport,
    plan: &CdcPlan,
    unassigned_ffs: usize,
) -> MatchResult {
    let s = &case.spec;
    let e = &s.expect;
    let mut res = MatchResult::default();

    let want = e.verdict.for_profile(profile).unwrap_or("pass");
    let got = verdict_str(report.verdict);
    if want != got {
        res.problems.push(format!(
            "verdict: expected `{want}`, got `{got}` ({})",
            report.reason
        ));
    }

    let active_reqs: Vec<_> = e
        .require
        .iter()
        .filter(|req| req.profile.is_none_or(|p| p == profile))
        .collect();

    // Required rule families for the active profile
    for req in &active_reqs {
        let compiled_glob = match req.sink_glob.as_deref() {
            Some(g) => match Glob::new(g) {
                Ok(gl) => Some(gl.compile_matcher()),
                Err(err) => {
                    res.problems
                        .push(format!("invalid expect.require.sink_glob `{g}`: {err}"));
                    continue;
                }
            },
            None => None,
        };
        let hits = report
            .findings
            .iter()
            .filter(|f| finding_matches(f, req, compiled_glob.as_ref()))
            .count();
        if hits >= req.min {
            res.satisfied.push(req.rule.clone());
        } else {
            res.problems.push(format!(
                "require `{}` (>= {} {}{}) not met: {hits} hit(s)",
                req.rule,
                req.min,
                req.severity,
                req.sink_glob
                    .as_deref()
                    .map(|g| format!(", sink {g}"))
                    .unwrap_or_default()
            ));
        }
    }

    // Forbidden rules (any severity >= warning)
    for f in &report.findings {
        if f.severity != Severity::Info && code_in(&e.forbid, &f.code) {
            res.problems
                .push(format!("forbidden rule `{}` fired on `{}`", f.code, f.sink));
        }
    }

    let required_codes: Vec<&str> = active_reqs.iter().map(|r| r.rule.as_str()).collect();
    match s.kind {
        CaseKind::Valid => {
            for f in &report.findings {
                match f.severity {
                    Severity::Error
                        if !code_in(&e.allow, &f.code)
                            && !code_in_exact(&required_codes, &f.code) =>
                    {
                        res.problems.push(format!(
                            "unexpected error [{}] {}: {}",
                            f.code, f.sink, f.detail
                        ));
                    }
                    Severity::Warning
                        if !code_in(&e.allow_warnings, &f.code)
                            && !code_in_exact(&required_codes, &f.code) =>
                    {
                        res.problems.push(format!(
                            "unexpected warning [{}] {}: {}",
                            f.code, f.sink, f.detail
                        ));
                    }
                    _ => {}
                }
            }
        }
        CaseKind::Buggy => {
            for f in &report.findings {
                if f.severity == Severity::Error
                    && !code_in_exact(&required_codes, &f.code)
                    && !code_in(&e.allow, &f.code)
                {
                    res.unexpected_errors.insert(f.code.clone());
                }
            }
            if strict_precision(case) && !res.unexpected_errors.is_empty() {
                res.problems.push(format!(
                    "precision: unexpected error rule(s) {:?}",
                    res.unexpected_errors
                ));
            }
        }
    }

    let max_unassigned = e
        .plan
        .as_ref()
        .and_then(|p| p.max_unassigned_ffs)
        .or_else(|| (case.spec.kind == CaseKind::Valid).then_some(0));
    if let Some(limit) = max_unassigned {
        if unassigned_ffs > limit {
            res.problems.push(format!(
                "plan.max_unassigned_ffs violated: got {unassigned_ffs} (expected {limit})"
            ));
        }
    }

    if let Some(ref pe) = e.plan {
        check_plan(pe, plan, &mut res.problems);
    }
    if let Some(ref fe) = e.formal {
        if let Some(ref fs) = report.formal {
            check_formal(fe, fs, &mut res.problems);
        } else {
            res.problems
                .push("expected formal summary, but formal engine did not run".into());
        }
    }
    if let Some(ref de) = e.dynamic {
        if let Some(ref ds) = report.dynamic {
            check_dynamic(de, ds, &mut res.problems);
        } else {
            res.problems
                .push("expected dynamic summary, but dynamic engine did not run".into());
        }
    }
    res
}

fn check_dynamic(de: &DynamicExpect, ds: &DynamicSummary, problems: &mut Vec<String>) {
    match de.expect.as_str() {
        "fail" => {
            let has_vcd = ds.violations.iter().any(|v| {
                v.vcd
                    .as_deref()
                    .is_some_and(|p| vcd_has_timestamps(Path::new(p)))
            });
            if ds.outcome != DynamicOutcome::Fail || !has_vcd {
                problems.push(format!(
                    "dynamic expected `fail` with VCD witness, got {:?} (viols={}, vcd={has_vcd})",
                    ds.outcome,
                    ds.violations.len()
                ));
            }
        }
        "pass" => {
            if ds.outcome != DynamicOutcome::Pass || !ds.violations.is_empty() {
                problems.push(format!(
                    "dynamic expected `pass`, got {:?} ({} violation(s))",
                    ds.outcome,
                    ds.violations.len()
                ));
            }
        }
        other => problems.push(format!(
            "unsupported expect.dynamic.expect `{other}` (expected `pass` or `fail`)"
        )),
    }
}

fn check_formal(fe: &FormalExpect, fs: &FormalSummary, problems: &mut Vec<String>) {
    let Some(kind) = ObligationKind::from_id(&fe.obligation) else {
        problems.push(format!("unknown formal obligation `{}`", fe.obligation));
        return;
    };
    let matching: Vec<_> = fs.results.iter().filter(|r| r.kind == kind).collect();
    match fe.expect.as_str() {
        "cex" => {
            let has_cex = matching.iter().any(|r| {
                r.outcome == FormalOutcome::Counterexample
                    && r.vcd
                        .as_deref()
                        .is_some_and(|p| vcd_has_timestamps(Path::new(p)))
            });
            if !has_cex {
                let got: Vec<_> = matching.iter().map(|r| r.outcome).collect();
                problems.push(format!(
                    "formal `{}` expected `cex` with VCD witness, got {:?}",
                    fe.obligation, got
                ));
            }
        }
        "proven" => {
            if matching.is_empty() {
                problems.push(format!(
                    "formal `{}` expected `proven`, but 0 obligations of this kind were generated",
                    fe.obligation
                ));
            } else {
                for r in &matching {
                    if !r.outcome.is_pass() {
                        problems.push(format!(
                            "formal `{}` obligation `{}` on `{}` expected pass, got {:?}",
                            fe.obligation, r.obligation_id, r.sink, r.outcome
                        ));
                    } else {
                        let is_quiescent_gray_pdr = r.kind == ObligationKind::Gray
                            && r.outcome == FormalOutcome::Proven
                            && r.engine.contains("quiescent-gray");
                        if r.cover_hits == 0 && !is_quiescent_gray_pdr {
                            problems.push(format!(
                                "formal `{}` obligation `{}` on `{}` passed with 0 cover hits (engine={})",
                                fe.obligation, r.obligation_id, r.sink, r.engine
                            ));
                        }
                    }
                }
            }
            if fs.counterexamples > 0 || fs.has_inconclusive() {
                problems.push(format!(
                    "formal summary had unexpected non-pass outcomes (cex={}, timeout={}, unknown={}, tool_err={})",
                    fs.counterexamples, fs.timeouts, fs.unknown, fs.tool_errors
                ));
            }
        }
        other => problems.push(format!(
            "unsupported expect.formal.expect `{other}` (expected `cex` or `proven`)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CdcReport, Verdict};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn profile_restricted_requirement_does_not_excuse_other_profile_findings() {
        let spec: crate::corpus::CaseSpec = serde_json::from_str(
            r#"{
  "schema": "cdc-corpus/1",
  "id": "b_prof_leak",
  "kind": "buggy",
  "family": "single",
  "description": "profile-scoped precision check",
  "origin": { "type": "self" },
  "design": { "top": "t", "files": ["dut.sv"] },
  "run": { "profiles": ["engineer", "benchmark"] },
  "expect": {
    "verdict": "fail",
    "require": [
      { "rule": "CDC-001" },
      { "rule": "CDC-010", "profile": "benchmark" }
    ]
  },
  "status": "active"
}"#,
        )
        .unwrap();
        let case = Case {
            dir: PathBuf::new(),
            spec,
        };
        let plan = CdcPlan {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            hard_violations: Vec::new(),
            rdc_findings: Vec::new(),
            sync_chains: Vec::new(),
            sync_buses: Vec::new(),
            payload_crossings: Vec::new(),
            reconvergences: Vec::new(),
            unclassified_crossings: Vec::new(),
            domain_matrix: Vec::new(),
            truncated_cones: 0,
            structural_ms: 0,
        };
        let report = CdcReport {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            profile: RunProfile::Engineer,
            verdict: Verdict::Fail,
            reason: "structural violation".into(),
            engines: BTreeMap::new(),
            findings: vec![
                Finding::structural(
                    Severity::Error,
                    "CDC-001",
                    Some("A".into()),
                    Some("B".into()),
                    Some("s".into()),
                    "d",
                    "unsync",
                    None,
                ),
                Finding::structural(
                    Severity::Error,
                    "CDC-010",
                    None,
                    Some("B".into()),
                    Some("in_p".into()),
                    "d",
                    "unconstrained",
                    None,
                ),
            ],
            suppressed: Vec::new(),
            carried_over: Vec::new(),
            baseline: None,
            formal: None,
            dynamic: None,
            metrics: BTreeMap::new(),
        };

        let eng_match = match_case(&case, RunProfile::Engineer, &report, &plan, 0);
        assert!(eng_match.unexpected_errors.contains("CDC-010"));
        assert!(
            eng_match.problems.iter().any(|p| p.contains("CDC-010")),
            "benchmark-only CDC-010 requirement must not excuse an engineer error: {:?}",
            eng_match.problems
        );

        let bm_match = match_case(&case, RunProfile::Benchmark, &report, &plan, 0);
        assert!(bm_match.unexpected_errors.is_empty());
        assert!(bm_match.problems.is_empty());
    }

    fn sample_gray_formal_result(
        outcome: FormalOutcome,
        engine: &str,
        cover_hits: usize,
        vcd: Option<String>,
    ) -> crate::formal::FormalResult {
        crate::formal::FormalResult {
            obligation_id: "OBL-GRAY:1".into(),
            kind: ObligationKind::Gray,
            src_domain: "A".into(),
            dst_domain: "B".into(),
            sink: "s".into(),
            outcome,
            engine: engine.into(),
            elapsed_ms: 1,
            vcd,
            cover_hits,
            log_tail: String::new(),
            src_loc: None,
        }
    }

    #[test]
    fn formal_cex_requires_timestamped_vcd_witness() {
        use std::fs;

        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_vcd = tmp.path().join("missing.vcd");
        let empty_vcd = tmp.path().join("empty.vcd");
        fs::write(&empty_vcd, "$enddefinitions $end\n").unwrap();
        let valid_vcd = tmp.path().join("valid.vcd");
        fs::write(
            &valid_vcd,
            "$var wire 1 ! clk $end\n$enddefinitions $end\n#0\n0!\n#5\n1!\n",
        )
        .unwrap();

        let cex_expect = FormalExpect {
            obligation: "OBL-GRAY".into(),
            expect: "cex".into(),
        };

        for (vcd_path, want_ok) in [
            (&missing_vcd, false),
            (&empty_vcd, false),
            (&valid_vcd, true),
        ] {
            let fs = FormalSummary::from_results(
                vec![sample_gray_formal_result(
                    FormalOutcome::Counterexample,
                    "smtbmc/bitwuzla",
                    0,
                    Some(vcd_path.display().to_string()),
                )],
                1,
                0,
                1,
            );
            let mut probs = Vec::new();
            check_formal(&cex_expect, &fs, &mut probs);
            assert_eq!(
                probs.is_empty(),
                want_ok,
                "{}: {probs:?}",
                vcd_path.display()
            );
        }
    }

    #[test]
    fn formal_proven_rejects_vacuous_bounded_pass_and_accepts_quiescent_gray_pdr() {
        let proven_expect = FormalExpect {
            obligation: "OBL-GRAY".into(),
            expect: "proven".into(),
        };
        for (outcome, engine, want_err) in [
            (
                FormalOutcome::BoundedPass,
                "smtbmc/bitwuzla",
                Some("0 cover hits"),
            ),
            (FormalOutcome::Proven, "abc/pdr(quiescent-gray)", None),
        ] {
            let fs = FormalSummary::from_results(
                vec![sample_gray_formal_result(outcome, engine, 0, None)],
                1,
                0,
                1,
            );
            let mut probs = Vec::new();
            check_formal(&proven_expect, &fs, &mut probs);
            match want_err {
                Some(needle) => assert!(
                    probs.iter().any(|p| p.contains(needle)),
                    "expected `{needle}`, got {probs:?}"
                ),
                None => assert!(probs.is_empty(), "{probs:?}"),
            }
        }
    }

    #[test]
    fn dynamic_fail_requires_timestamped_vcd_witness() {
        use crate::dynamic::DynamicViolation;
        use std::fs;

        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_vcd = tmp.path().join("missing.vcd");
        let header_only_vcd = tmp.path().join("header_only.vcd");
        fs::write(&header_only_vcd, "$enddefinitions $end\n").unwrap();
        let valid_vcd = tmp.path().join("valid.vcd");
        fs::write(
            &valid_vcd,
            "$var wire 1 ! clk $end\n$enddefinitions $end\n#0\n0!\n#5\n1!\n",
        )
        .unwrap();

        let dyn_expect = DynamicExpect {
            expect: "fail".into(),
            simulator: None,
            cycles: None,
            seeds: None,
        };
        let mk_dyn = |vcd_path: &Path| DynamicSummary {
            outcome: DynamicOutcome::Fail,
            simulator: "iverilog".into(),
            cycles: 64,
            seeds_run: 1,
            jitter_chains: 0,
            x_windows: 1,
            monitors: 1,
            activity_hits: 1,
            covered_obligations: BTreeSet::new(),
            violations: vec![DynamicViolation {
                rule_code: "CDC-012".into(),
                monitor_id: "fifo-monitor".into(),
                src_domain: "A".into(),
                dst_domain: "B".into(),
                sink: "q".into(),
                seed: 1,
                sim_time: 10,
                vcd: Some(vcd_path.display().to_string()),
                src_loc: None,
            }],
            log_tail: String::new(),
            elapsed_ms: 1,
        };
        for (vcd_path, want_ok) in [
            (&missing_vcd, false),
            (&header_only_vcd, false),
            (&valid_vcd, true),
        ] {
            let mut probs = Vec::new();
            check_dynamic(&dyn_expect, &mk_dyn(vcd_path), &mut probs);
            assert_eq!(
                probs.is_empty(),
                want_ok,
                "{}: {probs:?}",
                vcd_path.display()
            );
        }
    }

    #[test]
    fn valid_case_checks_max_unassigned_ffs_once() {
        let spec: crate::corpus::CaseSpec = serde_json::from_value(serde_json::json!({
            "schema": "cdc-corpus/1",
            "id": "t_single_unassigned_diag",
            "kind": "valid",
            "family": "single",
            "origin": { "type": "self" },
            "design": { "top": "t", "files": ["dut.sv"] },
            "constraints": { "sdc": "design.sdc" },
            "run": { "profiles": ["engineer", "benchmark"] },
            "expect": {
                "verdict": "pass",
                "plan": { "max_unassigned_ffs": 0 }
            }
        }))
        .unwrap();
        let case = Case {
            dir: PathBuf::new(),
            spec,
        };
        let plan = CdcPlan {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            hard_violations: Vec::new(),
            rdc_findings: Vec::new(),
            sync_chains: Vec::new(),
            sync_buses: Vec::new(),
            payload_crossings: Vec::new(),
            reconvergences: Vec::new(),
            unclassified_crossings: Vec::new(),
            domain_matrix: Vec::new(),
            truncated_cones: 0,
            structural_ms: 0,
        };
        let report = CdcReport {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            profile: RunProfile::Engineer,
            verdict: Verdict::Pass,
            reason: "ok".into(),
            engines: BTreeMap::new(),
            findings: Vec::new(),
            suppressed: Vec::new(),
            carried_over: Vec::new(),
            baseline: None,
            formal: None,
            dynamic: None,
            metrics: BTreeMap::new(),
        };
        let m = match_case(&case, RunProfile::Engineer, &report, &plan, 1);
        assert_eq!(m.problems.len(), 1, "problems={:?}", m.problems);
        assert!(m.problems[0].contains("max_unassigned_ffs"));
    }

    #[test]
    fn require_rule_family_uses_exact_matching_for_precision_while_allow_supports_globs() {
        let mk_case = |req_rule: &str, allow: Vec<&str>| -> Case {
            let spec: crate::corpus::CaseSpec = serde_json::from_value(serde_json::json!({
                "schema": "cdc-corpus/1",
                "id": "b_precision_exact",
                "kind": "buggy",
                "family": "single",
                "origin": { "type": "self" },
                "design": { "top": "t", "files": ["dut.sv"] },
                "constraints": { "sdc": "design.sdc" },
                "run": { "profiles": ["engineer"] },
                "expect": {
                    "verdict": "fail",
                    "require": [{ "rule": req_rule }],
                    "allow": allow
                }
            }))
            .unwrap();
            Case {
                dir: PathBuf::new(),
                spec,
            }
        };
        let plan = CdcPlan {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            hard_violations: Vec::new(),
            rdc_findings: Vec::new(),
            sync_chains: Vec::new(),
            sync_buses: Vec::new(),
            payload_crossings: Vec::new(),
            reconvergences: Vec::new(),
            unclassified_crossings: Vec::new(),
            domain_matrix: Vec::new(),
            truncated_cones: 0,
            structural_ms: 0,
        };
        let report = CdcReport {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            profile: RunProfile::Engineer,
            verdict: Verdict::Fail,
            reason: "structural violation".into(),
            engines: BTreeMap::new(),
            findings: vec![
                Finding::structural(
                    Severity::Error,
                    "CDC-001",
                    Some("A".into()),
                    Some("B".into()),
                    Some("s".into()),
                    "d",
                    "unsync",
                    None,
                ),
                Finding::structural(
                    Severity::Error,
                    "CDC-009",
                    Some("A".into()),
                    Some("B".into()),
                    Some("s".into()),
                    "lat",
                    "latch",
                    None,
                ),
                Finding::structural(
                    Severity::Error,
                    "SETUP-003",
                    None,
                    None,
                    None,
                    "in_p",
                    "untyped",
                    None,
                ),
            ],
            suppressed: Vec::new(),
            carried_over: Vec::new(),
            baseline: None,
            formal: None,
            dynamic: None,
            metrics: BTreeMap::new(),
        };

        let wildcard_req = mk_case("CDC-001|*", vec!["SETUP-*"]);
        let m_wild = match_case(&wildcard_req, RunProfile::Engineer, &report, &plan, 0);
        assert!(
            m_wild.unexpected_errors.contains("CDC-009"),
            "wildcard inside require.rule must not excuse unrelated CDC-009: {:?}",
            m_wild
        );
        assert!(
            !m_wild.unexpected_errors.contains("SETUP-003"),
            "allow prefix glob `SETUP-*` must still excuse SETUP-003: {:?}",
            m_wild
        );
    }
}
