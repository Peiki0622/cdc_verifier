//! Parallel corpus execution, outcome classification, quality gates and reporting.

use super::matcher::{match_case, strict_precision_origin, verdict_str, MatchResult};
use super::{Case, CaseKind, CaseStatus, OriginType};
use crate::config::{CdcConfig, ParamValue};
use crate::dynamic::DynamicRunOptions;
use crate::eda::yosys::FrontendKind;
use crate::formal::FormalRunOptions;
use crate::model::RunProfile;
use crate::pipeline::run::{load_or_elaborate, run_lint_on_netlist, LintRequest};
use crate::pipeline::waiver::WaiverEngine;
use crate::setup::sdc::SdcConstraints;
use globset::Glob;
use indexmap::IndexMap;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct RunnerOptions {
    /// Worker threads (repository policy: never more than 3).
    pub jobs: usize,
    /// Optional glob on case ID.
    pub filter: Option<String>,
    pub timeout_sec: u64,
    /// Select only formal-qualified cases (`expect.formal`).
    pub formal_only: bool,
    /// Select only dynamic-qualified cases (`expect.dynamic`).
    pub dynamic_only: bool,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        Self {
            jobs: 3,
            filter: None,
            timeout_sec: 60,
            formal_only: false,
            dynamic_only: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Pass,
    Fail,
    Skipped,
    HarnessError,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileRun {
    pub profile: RunProfile,
    pub verdict: Option<String>,
    pub problems: Vec<String>,
    pub unexpected_errors: Vec<String>,
    pub satisfied: Vec<String>,
    pub error_codes: Vec<String>,
    pub warning_codes: Vec<String>,
    pub harness_error: Option<String>,
    pub frontend: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseOutcome {
    pub id: String,
    pub kind: CaseKind,
    pub origin: OriginType,
    pub family: String,
    pub status: CaseStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    pub outcome: OutcomeKind,
    pub runs: Vec<ProfileRun>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QualificationSummary {
    pub total_cases: usize,
    pub valid_active: usize,
    pub buggy_active: usize,
    pub false_positives: Vec<String>,
    pub false_negatives: Vec<String>,
    pub harness_errors: Vec<String>,
    pub skipped: usize,
    pub external_precision: f64,
    pub strict_precision_cases: usize,
    pub rule_coverage: BTreeMap<String, usize>,
    pub counts_by_partition: BTreeMap<String, usize>,
    pub wall_ms: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub slowest: Option<(String, u64)>,
}

impl QualificationSummary {
    /// Hard quality gates of the qualification corpus (empty == all green).
    pub fn gate_failures(&self, min_external_precision: f64) -> Vec<String> {
        let mut g = Vec::new();
        if !self.false_positives.is_empty() {
            g.push(format!(
                "FP: {} valid case(s) flagged",
                self.false_positives.len()
            ));
        }
        if !self.false_negatives.is_empty() {
            g.push(format!(
                "FN: {} buggy case(s) missed",
                self.false_negatives.len()
            ));
        }
        if !self.harness_errors.is_empty() {
            g.push(format!("harness errors: {}", self.harness_errors.len()));
        }
        if self.valid_active + self.buggy_active == 0 {
            g.push("selection matched 0 active cases".to_string());
        }
        if !min_external_precision.is_finite() || !(0.0..=1.0).contains(&min_external_precision) {
            g.push(format!(
                "invalid min_external_precision `{min_external_precision}` (must be finite in 0.0..=1.0)"
            ));
        } else if !self.external_precision.is_finite()
            || self.external_precision < min_external_precision
        {
            g.push(format!(
                "external rule precision {:.1}% < {:.1}%",
                self.external_precision * 100.0,
                min_external_precision * 100.0
            ));
        }
        g
    }
}

fn json_to_param(key: &str, v: &serde_json::Value) -> Result<ParamValue, String> {
    match v {
        serde_json::Value::Number(n) => n.as_i64().map(ParamValue::Int).ok_or_else(|| {
            format!("design.params.{key} must be a 64-bit integer or string, got `{v}`")
        }),
        serde_json::Value::String(s) => Ok(ParamValue::Str(s.clone())),
        _ => Err(format!(
            "design.params.{key} must be a 64-bit integer or string, got `{v}`"
        )),
    }
}

fn harness_error_run(
    profile: RunProfile,
    err: &str,
    frontend: Option<String>,
    elapsed_ms: u64,
) -> ProfileRun {
    let first = err.lines().take(6).collect::<Vec<_>>().join(" | ");
    ProfileRun {
        profile,
        verdict: None,
        problems: Vec::new(),
        unexpected_errors: Vec::new(),
        satisfied: Vec::new(),
        error_codes: Vec::new(),
        warning_codes: Vec::new(),
        harness_error: Some(first),
        frontend,
        elapsed_ms,
    }
}

fn sorted_codes_by_severity(
    findings: &[crate::model::Finding],
    severity: crate::model::Severity,
) -> Vec<String> {
    let mut codes: Vec<String> = findings
        .iter()
        .filter(|f| f.severity == severity)
        .map(|f| f.code.clone())
        .collect();
    codes.sort();
    codes.dedup();
    codes
}

/// Build the lint request for a case (paths resolved relative to the case directory).
pub fn build_request(
    case: &Case,
    profile: RunProfile,
    timeout_sec: u64,
) -> Result<LintRequest, String> {
    let s = &case.spec;
    let d = &s.design;
    let sdc = match s.constraints.sdc {
        Some(ref p) => Some(SdcConstraints::load(&case.resolve(p)).map_err(|e| e.to_string())?),
        None => None,
    };
    let config = match s.constraints.config {
        Some(ref p) => Some(CdcConfig::load(&case.resolve(p)).map_err(|e| e.to_string())?),
        None => None,
    };
    let mut parameters: IndexMap<String, ParamValue> = IndexMap::with_capacity(d.params.len());
    for (k, v) in &d.params {
        parameters.insert(k.clone(), json_to_param(k, v)?);
    }
    Ok(LintRequest {
        top: Some(d.top.clone()),
        rtl_files: d.files.iter().map(|f| case.resolve(f)).collect(),
        filelist: d.filelist.as_ref().map(|f| case.resolve(f)),
        include_dirs: d.incdirs.iter().map(|f| case.resolve(f)).collect(),
        defines: d.defines.clone(),
        parameters,
        frontend: match d.frontend.as_str() {
            "auto" => FrontendKind::Auto,
            "slang" => FrontendKind::Slang,
            "verilog" => FrontendKind::Verilog,
            other => return Err(format!("unsupported design.frontend `{other}`")),
        },
        slang_flags: d.slang_flags.clone(),
        config,
        sdc,
        profile,
        min_sync_stages: s.run.options.min_sync_stages,
        raw_multibit_limit: s.run.options.raw_multibit_limit,
        sync_primitives: d.sync_primitives.clone(),
        timeout_sec,
        ..LintRequest::default()
    })
}

fn case_formal_options(case: &Case, req: &LintRequest) -> Option<FormalRunOptions> {
    let fe = case.spec.expect.formal.as_ref()?;
    let mut fopts = req
        .config
        .as_ref()
        .map(|c| FormalRunOptions::from_policy(&c.policy))
        .unwrap_or_default();
    // Micro-cases parallelize across cases (`jobs <= 3`); large multi-obligation project
    // designs may use their configured bounded worker pool under `enforce_cpu_cap(3)`.
    fopts.max_workers = if case.spec.origin.kind == OriginType::Project {
        fopts.max_workers.clamp(1, 2)
    } else {
        1
    };
    if fe.obligation == "OBL-PULSE" {
        fopts.pulse = true;
    }
    if fe.obligation == "OBL-GRAY" {
        fopts.gray = true;
    }
    if fe.obligation == "OBL-STABILITY" {
        fopts.stability = true;
    }
    Some(fopts)
}

fn case_dynamic_options(case: &Case, req: &LintRequest) -> Option<DynamicRunOptions> {
    let de = case.spec.expect.dynamic.as_ref()?;
    let mut dopts = req
        .config
        .as_ref()
        .map(|c| DynamicRunOptions::from_policy(&c.policy))
        .unwrap_or_default();
    if let Some(sim) = de.simulator {
        dopts.simulator = sim;
    }
    if let Some(c) = de.cycles {
        dopts.cycles = c;
    }
    if let Some(s) = de.seeds {
        dopts.seeds = s;
    }
    Some(dopts)
}

fn report_tool_error(report: &crate::model::CdcReport) -> Option<String> {
    if let Some(ref fs) = report.formal {
        if let Some(r) = fs
            .results
            .iter()
            .find(|r| r.outcome == crate::formal::FormalOutcome::ToolError)
        {
            let detail = r
                .log_tail
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("solver tool error");
            return Some(format!(
                "formal ToolError on `{}` (`{}`): {detail}",
                r.obligation_id, r.sink
            ));
        }
    }
    if let Some(ref ds) = report.dynamic {
        if ds.outcome == crate::dynamic::DynamicOutcome::ToolError {
            let detail = ds
                .log_tail
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("simulation tool error");
            return Some(format!("dynamic ToolError ({}): {detail}", ds.simulator));
        }
    }
    None
}

fn try_run_profile_on_netlist(
    case: &Case,
    nl: &crate::ir::netlist::Netlist,
    base_req: &LintRequest,
    profile: RunProfile,
    frontend_used: &str,
    pt0: Instant,
) -> Result<ProfileRun, String> {
    let mut req = base_req.clone();
    req.profile = profile;
    let mut formal = case_formal_options(case, &req);
    let mut dynamic = case_dynamic_options(case, &req);
    let _prof_scratch = if formal.is_some() || dynamic.is_some() {
        let td = tempfile::Builder::new()
            .prefix("cdc-corpus-prof-")
            .tempdir()
            .map_err(|e| format!("failed to allocate profile scratch tempdir: {e}"))?;
        let p = td.path().to_path_buf();
        if let Some(ref mut fopts) = formal {
            fopts.keep_work_dir = Some(p.clone());
        }
        if let Some(ref mut dopts) = dynamic {
            dopts.keep_work_dir = Some(p);
        }
        Some(td)
    } else {
        None
    };
    req.formal = formal;
    req.dynamic = dynamic;
    let waivers = match (profile, case.spec.constraints.waivers.as_ref()) {
        (RunProfile::Engineer, Some(w)) => {
            Some(WaiverEngine::load(&case.resolve(w)).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    let (setup, plan, report) = run_lint_on_netlist(nl, &req, waivers.as_ref(), None)?;
    if let Some(tool_err) = report_tool_error(&report) {
        return Err(tool_err);
    }
    let m: MatchResult = match_case(
        case,
        profile,
        &report,
        &plan,
        setup.summary.unassigned_flops,
    );
    Ok(ProfileRun {
        profile,
        verdict: Some(verdict_str(report.verdict).to_string()),
        problems: m.problems,
        unexpected_errors: m.unexpected_errors.into_iter().collect(),
        satisfied: m.satisfied,
        error_codes: sorted_codes_by_severity(&report.findings, crate::model::Severity::Error),
        warning_codes: sorted_codes_by_severity(&report.findings, crate::model::Severity::Warning),
        harness_error: None,
        frontend: Some(frontend_used.to_string()),
        elapsed_ms: pt0.elapsed().as_millis() as u64,
    })
}

fn run_profile_on_netlist(
    case: &Case,
    nl: &crate::ir::netlist::Netlist,
    base_req: &LintRequest,
    profile: RunProfile,
    frontend_used: &str,
) -> ProfileRun {
    let pt0 = Instant::now();
    try_run_profile_on_netlist(case, nl, base_req, profile, frontend_used, pt0).unwrap_or_else(
        |e| {
            harness_error_run(
                profile,
                &e,
                Some(frontend_used.to_string()),
                pt0.elapsed().as_millis() as u64,
            )
        },
    )
}

pub fn run_case(case: &Case, timeout_sec: u64) -> CaseOutcome {
    let s = &case.spec;
    let t0 = Instant::now();
    let runs: Vec<ProfileRun> = if s.status == CaseStatus::Skip || s.run.profiles.is_empty() {
        Vec::new()
    } else {
        // Elaborate netlist once per case; run the shared post-elaboration pipeline per profile.
        let first_prof = s.run.profiles[0];
        match build_request(case, first_prof, timeout_sec).and_then(|base_req| {
            let (nl, _, _, frontend_used) = load_or_elaborate(&base_req)?;
            Ok(s.run
                .profiles
                .iter()
                .map(|&profile| {
                    run_profile_on_netlist(case, &nl, &base_req, profile, &frontend_used)
                })
                .collect())
        }) {
            Ok(v) => v,
            Err(e) => vec![harness_error_run(
                first_prof,
                &e,
                None,
                t0.elapsed().as_millis() as u64,
            )],
        }
    };
    let harness = runs.iter().any(|r| r.harness_error.is_some());
    let ok = !runs.is_empty() && !harness && runs.iter().all(|r| r.problems.is_empty());
    let outcome = match s.status {
        CaseStatus::Skip => OutcomeKind::Skipped,
        CaseStatus::Active if harness => OutcomeKind::HarnessError,
        CaseStatus::Active if ok => OutcomeKind::Pass,
        CaseStatus::Active => OutcomeKind::Fail,
    };
    CaseOutcome {
        id: s.id.clone(),
        kind: s.kind,
        origin: s.origin.kind,
        family: s.family.clone(),
        status: s.status,
        skip_reason: s.skip_reason.clone(),
        outcome,
        runs,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    }
}

/// Run all (filtered) cases with a bounded worker pool; results keep input order.
pub fn run_corpus(cases: &[Case], opts: &RunnerOptions) -> Result<(Vec<CaseOutcome>, u64), String> {
    let matcher = match opts.filter.as_deref() {
        Some(pat) => Some(
            Glob::new(pat)
                .map_err(|e| format!("invalid `--filter` glob `{pat}`: {e}"))?
                .compile_matcher(),
        ),
        None => None,
    };
    let selected: Vec<&Case> = cases
        .iter()
        .filter(|c| {
            matcher
                .as_ref()
                .map(|m| m.is_match(&c.spec.id))
                .unwrap_or(true)
        })
        .filter(|c| !opts.formal_only || c.spec.expect.formal.is_some())
        .filter(|c| !opts.dynamic_only || c.spec.expect.dynamic.is_some())
        .collect();
    let mut order: Vec<usize> = (0..selected.len()).collect();
    order.sort_by_key(|&idx| {
        let s = &selected[idx].spec;
        let has_formal = s.expect.formal.is_some();
        let is_valid_formal = has_formal && s.kind == CaseKind::Valid;
        let has_dyn = s.expect.dynamic.is_some();
        let is_proj = s.origin.kind == OriginType::Project;
        std::cmp::Reverse((
            is_proj && has_formal,
            is_valid_formal,
            has_formal,
            has_dyn,
            is_proj,
        ))
    });
    let jobs = opts.jobs.clamp(1, 3);
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<CaseOutcome>>> = Mutex::new(vec![None; selected.len()]);
    crate::eda::runner::enforce_cpu_cap(3);
    let t0 = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                crate::eda::runner::enforce_cpu_cap(3);
                loop {
                    let pos = next.fetch_add(1, Ordering::SeqCst);
                    if pos >= order.len() {
                        break;
                    }
                    let i = order[pos];
                    let out = run_case(selected[i], opts.timeout_sec);
                    results.lock().expect("poisoned")[i] = Some(out);
                }
            });
        }
    });
    let wall = t0.elapsed().as_millis() as u64;
    let outs = results
        .into_inner()
        .expect("poisoned")
        .into_iter()
        .flatten()
        .collect();
    Ok((outs, wall))
}

pub fn summarize(outcomes: &[CaseOutcome], wall_ms: u64) -> QualificationSummary {
    let mut sum = QualificationSummary {
        total_cases: outcomes.len(),
        valid_active: 0,
        buggy_active: 0,
        false_positives: Vec::new(),
        false_negatives: Vec::new(),
        harness_errors: Vec::new(),
        skipped: 0,
        external_precision: 1.0,
        strict_precision_cases: 0,
        rule_coverage: BTreeMap::new(),
        counts_by_partition: BTreeMap::new(),
        wall_ms,
        p50_ms: 0,
        p95_ms: 0,
        slowest: None,
    };
    let (mut ext_total, mut ext_precise) = (0usize, 0usize);
    for o in outcomes {
        let origin = match o.origin {
            OriginType::SelfWritten => "self",
            OriginType::Mutant => "mutant",
            OriginType::External => "external",
            OriginType::Project => "project",
        };
        let kind = match o.kind {
            CaseKind::Valid => "valid",
            CaseKind::Buggy => "buggy",
        };
        let status = match o.status {
            CaseStatus::Active => "active",
            CaseStatus::Skip => "skip",
        };
        *sum.counts_by_partition
            .entry(format!("{origin}/{kind}/{status}"))
            .or_default() += 1;
        if o.status == CaseStatus::Active {
            match o.kind {
                CaseKind::Valid => sum.valid_active += 1,
                CaseKind::Buggy => sum.buggy_active += 1,
            }
        }
        if o.status == CaseStatus::Active
            && o.kind == CaseKind::Buggy
            && !strict_precision_origin(o.origin)
            && matches!(o.outcome, OutcomeKind::Pass | OutcomeKind::Fail)
        {
            ext_total += 1;
            if !o.runs.is_empty() && o.runs.iter().all(|r| r.unexpected_errors.is_empty()) {
                ext_precise += 1;
            }
        }
        match o.outcome {
            OutcomeKind::Pass => {
                if o.kind == CaseKind::Buggy {
                    for r in &o.runs {
                        for rule in &r.satisfied {
                            *sum.rule_coverage.entry(rule.clone()).or_default() += 1;
                        }
                    }
                    if strict_precision_origin(o.origin) {
                        sum.strict_precision_cases += 1;
                    }
                }
            }
            OutcomeKind::Fail => match o.kind {
                CaseKind::Valid => sum.false_positives.push(o.id.clone()),
                CaseKind::Buggy => sum.false_negatives.push(o.id.clone()),
            },
            OutcomeKind::Skipped => sum.skipped += 1,
            OutcomeKind::HarnessError => sum.harness_errors.push(o.id.clone()),
        }
    }
    if ext_total > 0 {
        sum.external_precision = ext_precise as f64 / ext_total as f64;
    }
    let mut times: Vec<(u64, &str)> = outcomes
        .iter()
        .filter(|o| o.outcome != OutcomeKind::Skipped)
        .map(|o| (o.elapsed_ms, o.id.as_str()))
        .collect();
    times.sort();
    if !times.is_empty() {
        sum.p50_ms = times[times.len() / 2].0;
        sum.p95_ms = times[(times.len() * 95 / 100).min(times.len() - 1)].0;
        let last = times[times.len() - 1];
        sum.slowest = Some((last.1.to_string(), last.0));
    }
    sum
}

/// Human-readable qualification report (summary + every non-green case with reasons).
pub fn format_report(
    sum: &QualificationSummary,
    outcomes: &[CaseOutcome],
    verbose: bool,
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "=== CDC Qualification Corpus ===");
    let _ = writeln!(
        s,
        "cases  : {} total | valid active {} | buggy active {} | skip {}",
        sum.total_cases, sum.valid_active, sum.buggy_active, sum.skipped
    );
    let _ = writeln!(
        s,
        "quality: FP {} | FN {} | harness errors {}",
        sum.false_positives.len(),
        sum.false_negatives.len(),
        sum.harness_errors.len()
    );
    let _ = writeln!(
        s,
        "precision: strict cases {} (100% enforced) | external {:.1}%",
        sum.strict_precision_cases,
        sum.external_precision * 100.0
    );
    let cov: Vec<String> = sum
        .rule_coverage
        .iter()
        .map(|(r, n)| format!("{r} {n}"))
        .collect();
    let _ = writeln!(s, "rules  : {}", cov.join(" | "));
    let parts: Vec<String> = sum
        .counts_by_partition
        .iter()
        .map(|(k, n)| format!("{k}={n}"))
        .collect();
    let _ = writeln!(s, "parts  : {}", parts.join(" "));
    let _ = writeln!(
        s,
        "time   : {:.1} s wall | p50 {} ms | p95 {} ms | slowest {}",
        sum.wall_ms as f64 / 1000.0,
        sum.p50_ms,
        sum.p95_ms,
        sum.slowest
            .as_ref()
            .map(|(id, ms)| format!("{id} {ms} ms"))
            .unwrap_or_default()
    );
    for o in outcomes {
        let show = match o.outcome {
            OutcomeKind::Fail | OutcomeKind::HarnessError => true,
            OutcomeKind::Skipped => verbose,
            OutcomeKind::Pass => false,
        };
        if !show {
            continue;
        }
        let tag = match o.outcome {
            OutcomeKind::Fail => "FAIL",
            OutcomeKind::HarnessError => "HARNESS",
            OutcomeKind::Skipped => "SKIP",
            OutcomeKind::Pass => unreachable!(),
        };
        let _ = writeln!(
            s,
            "[{tag}] {} ({:?}/{}){}",
            o.id,
            o.kind,
            o.family,
            o.skip_reason
                .as_deref()
                .map(|r| format!(" reason={r}"))
                .unwrap_or_default()
        );
        for r in &o.runs {
            if let Some(ref h) = r.harness_error {
                let _ = writeln!(s, "    {:?}: harness: {h}", r.profile);
                continue;
            }
            let _ = writeln!(
                s,
                "    {:?}: verdict={} errors={:?}",
                r.profile,
                r.verdict.as_deref().unwrap_or("-"),
                r.error_codes
            );
            for p in r.problems.iter().take(6) {
                let _ = writeln!(s, "      - {p}");
            }
        }
    }
    s
}

/// Markdown qualification report for `--report <out.md>`.
pub fn format_markdown_report(
    sum: &QualificationSummary,
    outcomes: &[CaseOutcome],
    min_external_precision: f64,
) -> String {
    let mut s = String::new();
    let gates = sum.gate_failures(min_external_precision);
    let _ = writeln!(s, "# CDC Qualification Report\n");
    let _ = writeln!(
        s,
        "- **Status**: {}\n- **Wall Time**: {:.1} s (p50 = {} ms, p95 = {} ms)\n",
        if gates.is_empty() {
            "PASS (all gates green)"
        } else {
            "FAIL"
        },
        sum.wall_ms as f64 / 1000.0,
        sum.p50_ms,
        sum.p95_ms
    );
    let _ = writeln!(s, "## Summary Metrics\n\n| Metric | Value |\n|---|---:|");
    for (k, v) in [
        ("Total cases", sum.total_cases.to_string()),
        ("Valid active", sum.valid_active.to_string()),
        ("Buggy active", sum.buggy_active.to_string()),
        ("Skipped", sum.skipped.to_string()),
        (
            "False positives (FP)",
            sum.false_positives.len().to_string(),
        ),
        (
            "False negatives (FN)",
            sum.false_negatives.len().to_string(),
        ),
        (
            "Strict precision cases (100%)",
            sum.strict_precision_cases.to_string(),
        ),
        (
            "External precision",
            format!("{:.1}%", sum.external_precision * 100.0),
        ),
    ] {
        let _ = writeln!(s, "| {k} | {v} |");
    }
    let _ = writeln!(s, "\n## Partitions\n\n| Partition | Cases |\n|---|---:|");
    for (k, n) in &sum.counts_by_partition {
        let escaped = k.replace('|', "\\|");
        let _ = writeln!(s, "| `{escaped}` | {n} |");
    }
    let _ = writeln!(s, "\n## Rule Coverage\n\n| Rule | Hits |\n|---|---:|");
    for (r, n) in &sum.rule_coverage {
        let escaped = r.replace('|', "\\|");
        let _ = writeln!(s, "| `{escaped}` | {n} |");
    }
    let mut slow: Vec<(u64, &str)> = outcomes
        .iter()
        .filter(|o| o.outcome != OutcomeKind::Skipped)
        .map(|o| (o.elapsed_ms, o.id.as_str()))
        .collect();
    slow.sort_by(|a, b| b.0.cmp(&a.0));
    let _ = writeln!(
        s,
        "\n## Slowest Cases (Top 5)\n\n| Case | Elapsed (ms) |\n|---|---:|"
    );
    for (ms, id) in slow.into_iter().take(5) {
        let escaped = id.replace('|', "\\|");
        let _ = writeln!(s, "| `{escaped}` | {ms} |");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_cfg_param_case_fixture(dir: &std::path::Path) -> Case {
        fs::write(
            dir.join("dut.sv"),
            "module p_top #(parameter int W = 1, parameter int K = 1) (\n\
             input logic clk_a, clk_b, rst_n, input logic [W-1:0] d_in, output logic [W-1:0] q_out\n\
             );\n\
             logic [W-1:0] a_q;\n\
             always_ff @(posedge clk_a or negedge rst_n) if (!rst_n) a_q <= '0; else a_q <= d_in;\n\
             always_ff @(posedge clk_b or negedge rst_n) if (!rst_n) q_out <= '0; else q_out <= a_q;\n\
             endmodule\n",
        )
        .unwrap();
        fs::write(
            dir.join("cfg.cdc.json"),
            r#"{
  "schema_version": "0.1",
  "top_module": "p_top",
  "mode": "multi_clock_cdc",
  "parameters": { "W": 4, "K": 2 },
  "clocks": [
    { "port": "clk_a", "width": 1, "domain_prefix": "A", "edge": "posedge" },
    { "port": "clk_b", "width": 1, "domain_prefix": "B", "edge": "posedge" }
  ],
  "resets": [
    { "port": "rst_n", "width": 1, "domain_prefix": "A", "active_low": true, "sync_release": true }
  ],
  "port_domain_rules": [
    { "port_prefix": "d_in", "domain_prefix": "A", "lanes": 1 },
    { "port_prefix": "q_out", "domain_prefix": "B", "lanes": 1 }
  ]
}"#,
        )
        .unwrap();
        let case_path = dir.join("case.json");
        fs::write(
            &case_path,
            r#"{
  "schema": "cdc-corpus/1",
  "id": "b_cfg_param",
  "kind": "buggy",
  "family": "bus",
  "description": "config parameter inheritance",
  "origin": { "type": "self" },
  "design": { "top": "p_top", "files": ["dut.sv"], "params": { "K": 9 } },
  "constraints": { "config": "cfg.cdc.json" },
  "run": { "profiles": ["engineer", "benchmark"] },
  "expect": { "verdict": "fail", "require": [{ "rule": "CDC-001", "min": 4 }] },
  "status": "active"
}"#,
        )
        .unwrap();
        Case::load(&case_path).expect("load case")
    }

    #[test]
    fn build_request_carries_explicit_design_param_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let case = write_cfg_param_case_fixture(tmp.path());
        let req = build_request(&case, RunProfile::Engineer, 30).expect("build request");
        assert_eq!(req.parameters.len(), 1);
        assert_eq!(req.parameters.get("W"), None);
        assert_eq!(req.parameters.get("K"), Some(&ParamValue::Int(9)));
        assert_eq!(
            req.config.as_ref().unwrap().parameters.get("W"),
            Some(&ParamValue::Int(4))
        );
    }

    #[test]
    fn run_case_elaborates_with_inherited_config_parameter_width() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let case = write_cfg_param_case_fixture(tmp.path());
        let out = run_case(&case, 30);
        assert_eq!(
            out.outcome,
            OutcomeKind::Pass,
            "expected 4-bit elaboration from config parameter W=4: {:?}",
            out.runs
        );
    }

    #[test]
    fn run_case_design_param_overrides_config_parameter_width() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut case = write_cfg_param_case_fixture(tmp.path());
        case.spec
            .design
            .params
            .insert("W".into(), serde_json::json!(2));
        let out = run_case(&case, 30);
        assert_eq!(out.outcome, OutcomeKind::Fail, "{:?}", out.runs);
        assert!(
            out.runs[0].problems.iter().any(|p| p.contains("2 hit(s)")),
            "expected 2-bit override hit count, got {:?}",
            out.runs
        );
    }

    #[test]
    fn format_markdown_report_escapes_pipe_in_rule_family_table_cells() {
        let mut rule_coverage = BTreeMap::new();
        rule_coverage.insert("CDC-002|CDC-005".to_string(), 7usize);
        let sum = QualificationSummary {
            total_cases: 1,
            valid_active: 0,
            buggy_active: 1,
            false_positives: Vec::new(),
            false_negatives: Vec::new(),
            harness_errors: Vec::new(),
            skipped: 0,
            external_precision: 1.0,
            strict_precision_cases: 1,
            rule_coverage,
            counts_by_partition: BTreeMap::new(),
            wall_ms: 5,
            p50_ms: 5,
            p95_ms: 5,
            slowest: None,
        };
        let md = format_markdown_report(&sum, &[], 0.90);
        assert!(
            md.contains("| `CDC-002\\|CDC-005` | 7 |"),
            "expected escaped pipe in rule table cell:\n{md}"
        );
    }

    #[test]
    fn waiver_load_error_isolates_to_engineer_profile_without_discarding_benchmark_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("dut.sv"),
            "module w_top (input logic clk_a, clk_b, rst_n, d_in, output logic q_out);\n\
             logic a_q;\n\
             always_ff @(posedge clk_a or negedge rst_n) if (!rst_n) a_q <= 1'b0; else a_q <= d_in;\n\
             always_ff @(posedge clk_b or negedge rst_n) if (!rst_n) q_out <= 1'b0; else q_out <= a_q;\n\
             endmodule\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("design.sdc"),
            "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14 [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
             set_input_delay 1 -clock clk_a [get_ports {rst_n d_in}]\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("broken_waivers.yaml"),
            "waivers: [unclosed\n",
        )
        .unwrap();
        let case_path = tmp.path().join("case.json");
        fs::write(
            &case_path,
            r#"{
  "schema": "cdc-corpus/1",
  "id": "b_broken_waiver",
  "kind": "buggy",
  "family": "unsync",
  "description": "malformed waiver file only affects engineer profile",
  "origin": { "type": "self" },
  "design": { "top": "w_top", "files": ["dut.sv"] },
  "constraints": { "sdc": "design.sdc", "waivers": "broken_waivers.yaml" },
  "run": { "profiles": ["benchmark", "engineer"] },
  "expect": { "verdict": "fail", "require": [{ "rule": "CDC-001", "min": 1 }] },
  "status": "active"
}"#,
        )
        .unwrap();
        let case = Case::load(&case_path).expect("load case");
        let out = run_case(&case, 30);
        assert_eq!(out.outcome, OutcomeKind::HarnessError);
        assert_eq!(out.runs.len(), 2);
        assert_eq!(out.runs[0].profile, RunProfile::Benchmark);
        assert!(out.runs[0].harness_error.is_none());
        assert_eq!(out.runs[0].verdict.as_deref(), Some("fail"));
        assert_eq!(out.runs[1].profile, RunProfile::Engineer);
        assert!(out.runs[1].harness_error.is_some());
    }

    #[test]
    fn active_case_with_elaboration_failure_reports_harness_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("dut.sv"), "module broken_syntax (\n").unwrap();
        fs::write(tmp.path().join("design.sdc"), "# minimal\n").unwrap();
        let case_path = tmp.path().join("case.json");
        fs::write(
            &case_path,
            r#"{
  "schema": "cdc-corpus/1",
  "id": "b_broken_rtl",
  "kind": "valid",
  "family": "single",
  "origin": { "type": "self" },
  "design": { "top": "broken_syntax", "files": ["dut.sv"] },
  "constraints": { "sdc": "design.sdc" },
  "run": { "profiles": ["engineer", "benchmark"] },
  "expect": { "verdict": "pass" },
  "status": "active"
}"#,
        )
        .unwrap();
        let case = Case::load(&case_path).expect("load case");
        let out = run_case(&case, 30);
        assert_eq!(out.outcome, OutcomeKind::HarnessError);
    }

    #[test]
    fn gate_failures_rejects_nan_and_out_of_range_min_external_precision() {
        let sum = QualificationSummary {
            total_cases: 1,
            valid_active: 1,
            buggy_active: 0,
            false_positives: Vec::new(),
            false_negatives: Vec::new(),
            harness_errors: Vec::new(),
            skipped: 0,
            external_precision: 1.0,
            strict_precision_cases: 0,
            rule_coverage: BTreeMap::new(),
            counts_by_partition: BTreeMap::new(),
            wall_ms: 1,
            p50_ms: 1,
            p95_ms: 1,
            slowest: None,
        };
        assert!(sum.gate_failures(0.90).is_empty());
        for bad in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
            let fails = sum.gate_failures(bad);
            assert!(
                fails.iter().any(|g| g.contains("min_external_precision")),
                "expected min_external_precision gate failure for `{bad}`, got {fails:?}"
            );
        }
    }

    #[test]
    fn external_precision_counts_failing_active_external_buggy_outcomes() {
        let mk_ext_buggy = |id: &str, outcome: OutcomeKind, unexpected: Vec<String>| CaseOutcome {
            id: id.into(),
            kind: CaseKind::Buggy,
            origin: OriginType::External,
            family: "external".into(),
            status: CaseStatus::Active,
            skip_reason: None,
            outcome,
            runs: vec![ProfileRun {
                profile: RunProfile::Engineer,
                verdict: Some("fail".into()),
                problems: Vec::new(),
                unexpected_errors: unexpected,
                satisfied: Vec::new(),
                error_codes: Vec::new(),
                warning_codes: Vec::new(),
                harness_error: None,
                frontend: None,
                elapsed_ms: 1,
            }],
            elapsed_ms: 1,
        };
        let sum = summarize(
            &[
                mk_ext_buggy("ext_ok", OutcomeKind::Pass, vec![]),
                mk_ext_buggy(
                    "ext_fn_and_noisy",
                    OutcomeKind::Fail,
                    vec!["CDC-009".into()],
                ),
            ],
            2,
        );
        assert!(
            (sum.external_precision - 0.5).abs() < 1e-9,
            "expected 50% external precision when one of two external buggy cases emits unexpected errors: {}",
            sum.external_precision
        );
    }

    #[test]
    fn run_corpus_propagates_invalid_glob_and_returns_empty_for_valid_miss() {
        let bad = run_corpus(
            &[],
            &RunnerOptions {
                filter: Some("[unclosed".into()),
                ..RunnerOptions::default()
            },
        );
        assert!(bad.is_err(), "{bad:?}");

        let (outs, _) = run_corpus(
            &[],
            &RunnerOptions {
                filter: Some("nonexistent.*".into()),
                ..RunnerOptions::default()
            },
        )
        .expect("valid glob");
        assert!(outs.is_empty());
    }

    fn empty_test_report() -> crate::model::CdcReport {
        use crate::model::{CdcReport, Verdict};
        use std::collections::BTreeMap;

        CdcReport {
            schema_version: "0.2".into(),
            top_module: "t".into(),
            profile: RunProfile::Engineer,
            verdict: Verdict::Inconclusive,
            reason: "r".into(),
            engines: BTreeMap::new(),
            findings: Vec::new(),
            suppressed: Vec::new(),
            carried_over: Vec::new(),
            baseline: None,
            formal: None,
            dynamic: None,
            metrics: BTreeMap::new(),
        }
    }

    #[test]
    fn report_tool_error_routes_formal_tool_error_while_preserving_timeouts_and_cex() {
        use crate::formal::{FormalOutcome, FormalResult, FormalSummary, ObligationKind};

        let mk_formal = |outcome: FormalOutcome| {
            let mut rep = empty_test_report();
            rep.formal = Some(FormalSummary::from_results(
                vec![FormalResult {
                    obligation_id: "OBL-GRAY:1".into(),
                    kind: ObligationKind::Gray,
                    src_domain: "a".into(),
                    dst_domain: "b".into(),
                    sink: "s".into(),
                    outcome,
                    engine: "sby".into(),
                    elapsed_ms: 1,
                    vcd: None,
                    cover_hits: 0,
                    log_tail: "solver missing".into(),
                    src_loc: None,
                }],
                1,
                0,
                1,
            ));
            rep
        };
        assert!(report_tool_error(&mk_formal(FormalOutcome::ToolError))
            .is_some_and(|e| e.contains("formal ToolError") && e.contains("solver missing")));
        for non_tool_err in [
            FormalOutcome::Proven,
            FormalOutcome::BoundedPass,
            FormalOutcome::Counterexample,
            FormalOutcome::Timeout,
            FormalOutcome::Unknown,
        ] {
            assert_eq!(report_tool_error(&mk_formal(non_tool_err)), None);
        }
    }

    #[test]
    fn report_tool_error_routes_dynamic_tool_error_while_preserving_timeouts_and_fail() {
        use crate::dynamic::{DynamicOutcome, DynamicSummary};
        use std::collections::BTreeSet;

        let mk_dyn = |outcome: DynamicOutcome| {
            let mut rep = empty_test_report();
            rep.dynamic = Some(DynamicSummary {
                outcome,
                simulator: "iverilog".into(),
                cycles: 64,
                seeds_run: 1,
                jitter_chains: 0,
                x_windows: 0,
                monitors: 0,
                activity_hits: 0,
                covered_obligations: BTreeSet::new(),
                violations: Vec::new(),
                log_tail: "compile error".into(),
                elapsed_ms: 1,
            });
            rep
        };
        assert!(report_tool_error(&mk_dyn(DynamicOutcome::ToolError))
            .is_some_and(|e| e.contains("dynamic ToolError") && e.contains("compile error")));
        for non_tool_err in [
            DynamicOutcome::Pass,
            DynamicOutcome::Fail,
            DynamicOutcome::Timeout,
            DynamicOutcome::Skipped,
        ] {
            assert_eq!(report_tool_error(&mk_dyn(non_tool_err)), None);
        }
    }
}
