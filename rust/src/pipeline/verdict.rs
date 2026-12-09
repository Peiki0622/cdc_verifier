//! Unified verdict synthesis combining Setup, Structural, RDC, Formal, Waivers, and Baseline diffing.

use crate::dynamic::{DynamicOutcome, DynamicSummary};
use crate::formal::{FormalOutcome, FormalSummary, ObligationKind};
use crate::model::{
    CdcPlan, CdcReport, EngineStatus, Finding, RunProfile, SetupSummary, Severity, Verdict,
};
use crate::pipeline::baseline::BaselineFilter;
use crate::pipeline::waiver::WaiverEngine;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy)]
pub struct VerdictOptions {
    pub profile: RunProfile,
    pub strict: bool,
    pub report_reconvergence: bool,
}

impl Default for VerdictOptions {
    fn default() -> Self {
        Self {
            profile: RunProfile::Engineer,
            strict: false,
            report_reconvergence: true,
        }
    }
}

pub fn synthesize_structural_report(
    setup: &SetupSummary,
    plan: &CdcPlan,
    waivers: Option<&WaiverEngine>,
    baseline: Option<&BaselineFilter>,
    opts: VerdictOptions,
) -> CdcReport {
    synthesize_report(setup, plan, None, waivers, baseline, opts)
}

pub fn synthesize_report(
    setup: &SetupSummary,
    plan: &CdcPlan,
    formal: Option<&FormalSummary>,
    waivers: Option<&WaiverEngine>,
    baseline: Option<&BaselineFilter>,
    opts: VerdictOptions,
) -> CdcReport {
    synthesize_full_report(setup, plan, formal, None, waivers, baseline, opts)
}

pub fn synthesize_full_report(
    setup: &SetupSummary,
    plan: &CdcPlan,
    formal: Option<&FormalSummary>,
    dynamic: Option<&DynamicSummary>,
    waivers: Option<&WaiverEngine>,
    baseline: Option<&BaselineFilter>,
    opts: VerdictOptions,
) -> CdcReport {
    let mut raw_findings: Vec<Finding> = Vec::new();
    raw_findings.extend(setup.findings.iter().cloned());
    raw_findings.extend(plan.hard_violations.iter().cloned());
    raw_findings.extend(plan.rdc_findings.iter().cloned());

    // Surface reconvergence points structurally unless formal or dynamic actually checked that crossing.
    if opts.report_reconvergence {
        let mut formal_checked: std::collections::HashMap<(&str, &str, &str), usize> =
            std::collections::HashMap::new();
        if let Some(fs) = formal {
            for fr in &fs.results {
                if fr.kind == ObligationKind::Reconvergence && fr.outcome != FormalOutcome::Skipped
                {
                    *formal_checked
                        .entry((
                            fr.src_domain.as_str(),
                            fr.dst_domain.as_str(),
                            fr.sink.as_str(),
                        ))
                        .or_insert(0) += 1;
                }
            }
        }
        let mut dyn_viol_checked: HashSet<(&str, &str, &str)> = HashSet::new();
        if let Some(ds) = dynamic {
            for v in &ds.violations {
                if v.rule_code == "CDC-006" {
                    dyn_viol_checked.insert((
                        v.src_domain.as_str(),
                        v.dst_domain.as_str(),
                        v.sink.as_str(),
                    ));
                }
            }
        }
        for (idx, r) in plan.reconvergences.iter().enumerate() {
            if !r.via_mux_only {
                let key = (
                    r.src_domain.as_str(),
                    r.dst_domain.as_str(),
                    r.sink.as_str(),
                );
                let by_formal = if let Some(c) = formal_checked.get_mut(&key).filter(|c| **c > 0) {
                    *c -= 1;
                    true
                } else {
                    false
                };
                let ord = r
                    .reconv_id
                    .strip_prefix("reconv_")
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| (idx + 1).to_string(), str::to_string);
                let obl_id = format!("OBL-RECONV:{ord}");
                let by_dynamic = dynamic.is_some_and(|ds| {
                    ds.outcome != DynamicOutcome::Skipped
                        && (dyn_viol_checked.contains(&key)
                            || ds.covered_obligations.contains(&obl_id))
                });
                if by_formal || by_dynamic {
                    continue;
                }
            }
            let sev = if r.via_mux_only || opts.profile == RunProfile::Benchmark {
                Severity::Info
            } else {
                Severity::Warning
            };
            raw_findings.push(Finding::structural(
                sev,
                "CDC-006",
                Some(r.src_domain.clone()),
                Some(r.dst_domain.clone()),
                Some(r.sync_groups.join(",")),
                r.sink.clone(),
                format!(
                    "reconvergence of {} independent sync paths [{}] from `{}` in `{}`{}",
                    r.sync_groups.len(),
                    r.sync_groups.join(", "),
                    r.src_domain,
                    r.dst_domain,
                    if r.via_mux_only { " (via mux)" } else { "" }
                ),
                r.src_loc.clone(),
            ));
        }
    }

    let mut formal_violation_fps: HashSet<String> = HashSet::new();
    let mut dyn_violation_fps: HashSet<String> = HashSet::new();

    if let Some(fs) = formal {
        let mut seen_fp: HashSet<String> = HashSet::new();
        for r in &fs.results {
            let is_cex = r.outcome == FormalOutcome::Counterexample;
            let f_opt = match r.outcome {
                FormalOutcome::Counterexample => Some(Finding::formal(
                    Severity::Error,
                    r.kind.rule_code(),
                    Some(r.src_domain.clone()),
                    Some(r.dst_domain.clone()),
                    None,
                    r.sink.clone(),
                    format!(
                        "formal {} counterexample on `{}` ({} -> {}, engine={}{})",
                        r.kind.id(),
                        r.sink,
                        r.src_domain,
                        r.dst_domain,
                        r.engine,
                        r.vcd
                            .as_deref()
                            .map(|v| format!(", vcd={v}"))
                            .unwrap_or_default()
                    ),
                    r.src_loc.clone(),
                    r.vcd.clone(),
                )),
                FormalOutcome::Timeout | FormalOutcome::Unknown | FormalOutcome::ToolError => {
                    let sev = if opts.profile == RunProfile::Benchmark {
                        Severity::Error
                    } else {
                        Severity::Warning
                    };
                    Some(Finding::formal(
                        sev,
                        r.kind.rule_code(),
                        Some(r.src_domain.clone()),
                        Some(r.dst_domain.clone()),
                        None,
                        r.sink.clone(),
                        format!(
                            "formal {} obligation `{}` inconclusive ({:?})",
                            r.kind.id(),
                            r.obligation_id,
                            r.outcome
                        ),
                        r.src_loc.clone(),
                        None,
                    ))
                }
                FormalOutcome::Proven | FormalOutcome::BoundedPass | FormalOutcome::Skipped => None,
            };
            if let Some(f) = f_opt {
                let fp = f.fingerprint();
                if is_cex {
                    formal_violation_fps.insert(fp.clone());
                }
                if seen_fp.insert(fp.clone()) {
                    raw_findings.push(f);
                } else if is_cex {
                    if let Some(slot) = raw_findings
                        .iter_mut()
                        .find(|prev| prev.engine == "formal" && prev.fingerprint() == fp)
                    {
                        *slot = f;
                    }
                }
            }
        }
    }

    if let Some(ds) = dynamic {
        let mut seen_fp: HashSet<String> = HashSet::new();
        for v in &ds.violations {
            let f = Finding::dynamic(
                Severity::Error,
                v.rule_code.clone(),
                Some(v.src_domain.clone()),
                Some(v.dst_domain.clone()),
                v.sink.clone(),
                format!(
                    "dynamic {} violation on `{}` ({} -> {}, sim={}, seed={}, time={}{})",
                    v.monitor_id,
                    v.sink,
                    v.src_domain,
                    v.dst_domain,
                    ds.simulator,
                    v.seed,
                    v.sim_time,
                    v.vcd
                        .as_deref()
                        .map(|p| format!(", vcd={p}"))
                        .unwrap_or_default()
                ),
                v.src_loc.clone(),
                v.vcd.clone(),
            );
            let fp = f.fingerprint();
            dyn_violation_fps.insert(fp.clone());
            if seen_fp.insert(fp) {
                raw_findings.push(f);
            }
        }
        if ds.outcome.is_inconclusive() {
            let sev = if opts.profile == RunProfile::Benchmark {
                Severity::Error
            } else {
                Severity::Warning
            };
            raw_findings.push(Finding::dynamic(
                sev,
                "CDC-DYN",
                None,
                None,
                plan.top_module.clone(),
                format!(
                    "dynamic simulation {:?} ({}): {}",
                    ds.outcome, ds.simulator, ds.log_tail
                ),
                None,
                None,
            ));
        }
    }

    if opts.strict {
        for f in &mut raw_findings {
            if f.severity == Severity::Warning {
                f.severity = Severity::Error;
            }
        }
    }

    // Waivers and baseline diffing are active only in Engineer mode; Benchmark enforces zero-waiver determinism.
    let (active_after_waivers, suppressed) = match (opts.profile, waivers) {
        (RunProfile::Engineer, Some(w)) => w.apply(raw_findings),
        _ => (raw_findings, Vec::new()),
    };

    let (final_findings, carried_over, baseline_summary) = match (opts.profile, baseline) {
        (RunProfile::Engineer, Some(b)) => {
            match b.diff(&plan.top_module, active_after_waivers.clone()) {
                Ok((new_f, carried, sum)) => (new_f, carried, Some(sum)),
                Err(err) => {
                    let mut f = active_after_waivers;
                    f.push(Finding::setup(
                        Severity::Error,
                        "SETUP-002",
                        "<baseline>",
                        err.to_string(),
                        None,
                    ));
                    (f, Vec::new(), None)
                }
            }
        }
        _ => (active_after_waivers, Vec::new(), None),
    };

    let setup_errors = final_findings
        .iter()
        .filter(|f| f.engine == "setup" && f.severity == Severity::Error)
        .count();
    let structural_errors = final_findings
        .iter()
        .filter(|f| {
            (f.engine == "structural" || f.engine == "rdc") && f.severity == Severity::Error
        })
        .count();
    let formal_violations = final_findings
        .iter()
        .filter(|f| {
            f.engine == "formal"
                && f.severity == Severity::Error
                && formal_violation_fps.contains(&f.fingerprint())
        })
        .count();
    let formal_inconclusive = final_findings
        .iter()
        .filter(|f| f.engine == "formal" && !formal_violation_fps.contains(&f.fingerprint()))
        .count();
    let dynamic_violations = final_findings
        .iter()
        .filter(|f| {
            f.engine == "dynamic"
                && f.severity == Severity::Error
                && dyn_violation_fps.contains(&f.fingerprint())
        })
        .count();
    let dynamic_inconclusive = final_findings
        .iter()
        .filter(|f| f.engine == "dynamic" && !dyn_violation_fps.contains(&f.fingerprint()))
        .count();
    let total_warnings = final_findings
        .iter()
        .filter(|f| f.severity == Severity::Warning)
        .count();

    let formal_status = match formal {
        None => EngineStatus::Skip,
        Some(_) if formal_violations > 0 => EngineStatus::Fail,
        Some(fs) if formal_inconclusive > 0 && fs.timeouts > 0 => EngineStatus::Timeout,
        Some(fs) if formal_inconclusive > 0 && (fs.tool_errors + fs.unknown > 0) => {
            EngineStatus::Error
        }
        Some(fs) if fs.bounded_pass > 0 => EngineStatus::BoundedPass,
        Some(_) => EngineStatus::Pass,
    };
    let dynamic_status = match dynamic {
        None => EngineStatus::Skip,
        Some(ds) if ds.outcome == DynamicOutcome::Skipped => EngineStatus::Skip,
        Some(_) if dynamic_violations > 0 => EngineStatus::Fail,
        Some(ds) if dynamic_inconclusive > 0 && ds.outcome == DynamicOutcome::Timeout => {
            EngineStatus::Timeout
        }
        Some(ds) if dynamic_inconclusive > 0 && ds.outcome == DynamicOutcome::ToolError => {
            EngineStatus::Error
        }
        Some(_) => EngineStatus::Pass,
    };

    let mut engines = BTreeMap::new();
    engines.insert(
        "setup".to_string(),
        if setup_errors > 0 {
            EngineStatus::Fail
        } else {
            EngineStatus::Pass
        },
    );
    engines.insert(
        "structural".to_string(),
        if structural_errors > 0 {
            EngineStatus::Fail
        } else {
            EngineStatus::Pass
        },
    );
    engines.insert("formal".to_string(), formal_status);
    engines.insert("dynamic".to_string(), dynamic_status);

    let dyn_covered_formal_timeout = opts.profile == RunProfile::Engineer
        && formal.is_some_and(|fs| {
            fs.tool_errors == 0
                && fs.counterexamples == 0
                && fs.unknown == 0
                && fs.timeouts > 0
                && dynamic.is_some_and(|ds| {
                    ds.outcome == DynamicOutcome::Pass
                        && fs.results.iter().all(|r| {
                            r.outcome != FormalOutcome::Timeout
                                || ds.covered_obligations.contains(&r.obligation_id)
                        })
                })
        });

    let mut pass_counts: std::collections::HashMap<(ObligationKind, &str, &str, &str), usize> =
        std::collections::HashMap::new();
    if let Some(fs) = formal {
        for fr in &fs.results {
            if fr.outcome.is_pass() {
                *pass_counts
                    .entry((
                        fr.kind,
                        fr.src_domain.as_str(),
                        fr.dst_domain.as_str(),
                        fr.sink.as_str(),
                    ))
                    .or_insert(0) += 1;
            }
        }
    }
    let (owed_rec, owed_gray) = if opts.profile == RunProfile::Benchmark {
        let mut rec_rem = 0usize;
        for r in plan.reconvergences.iter().filter(|r| !r.via_mux_only) {
            let key = (
                ObligationKind::Reconvergence,
                r.src_domain.as_str(),
                r.dst_domain.as_str(),
                r.sink.as_str(),
            );
            if let Some(c) = pass_counts.get_mut(&key).filter(|c| **c > 0) {
                *c -= 1;
            } else {
                rec_rem += 1;
            }
        }
        let mut gray_rem = 0usize;
        for b in plan.sync_buses.iter().filter(|b| b.attr_only_gray_hint) {
            let key = (
                ObligationKind::Gray,
                b.src_domain.as_str(),
                b.dst_domain.as_str(),
                b.dst_base_name.as_str(),
            );
            if let Some(c) = pass_counts.get_mut(&key).filter(|c| **c > 0) {
                *c -= 1;
            } else {
                gray_rem += 1;
            }
        }
        (rec_rem, gray_rem)
    } else {
        (0, 0)
    };
    let ((unproved_rec, unproved_gray), (deferred_reconv, deferred_gray)) =
        if opts.report_reconvergence || formal.is_some() {
            ((owed_rec, owed_gray), (0, 0))
        } else {
            ((0, 0), (owed_rec, owed_gray))
        };

    let (verdict, reason) = if structural_errors > 0 {
        (
            Verdict::Fail,
            format!("{structural_errors} structural/RDC error(s) detected"),
        )
    } else if formal_violations > 0 {
        (
            Verdict::Fail,
            format!("{formal_violations} formal CDC error(s) detected"),
        )
    } else if dynamic_violations > 0 {
        (
            Verdict::Fail,
            format!("{dynamic_violations} dynamic CDC error(s) detected"),
        )
    } else if setup_errors > 0 {
        if opts.profile == RunProfile::Benchmark {
            (
                Verdict::Inconclusive,
                format!("{setup_errors} setup coverage error(s) in benchmark mode"),
            )
        } else {
            (
                Verdict::Fail,
                format!("{setup_errors} setup error(s) detected"),
            )
        }
    } else if dynamic_inconclusive > 0 && dynamic.is_some_and(|ds| ds.outcome.is_inconclusive()) {
        let ds = dynamic.unwrap();
        (
            Verdict::Inconclusive,
            format!("dynamic simulation {:?} ({})", ds.outcome, ds.simulator),
        )
    } else if formal_inconclusive > 0
        && formal.is_some_and(FormalSummary::has_inconclusive)
        && !dyn_covered_formal_timeout
    {
        let fs = formal.unwrap();
        (
            Verdict::Inconclusive,
            format!(
                "{} formal obligation(s) inconclusive (timeout={}, unknown={}, tool_error={})",
                fs.timeouts + fs.unknown + fs.tool_errors,
                fs.timeouts,
                fs.unknown,
                fs.tool_errors
            ),
        )
    } else if unproved_rec > 0 || unproved_gray > 0 {
        (
            Verdict::Inconclusive,
            format!(
                "formal proof required in benchmark mode (unproved reconvergence={unproved_rec}, unproved attr-only gray buses={unproved_gray})"
            ),
        )
    } else if plan.truncated_cones > 0 {
        (
            Verdict::Inconclusive,
            format!(
                "analysis incomplete: {} combinational cone(s) hit traversal limit",
                plan.truncated_cones
            ),
        )
    } else if deferred_reconv > 0 || deferred_gray > 0 {
        (
            Verdict::Pass,
            format!(
                "CDC/RDC checks passed ({} warning(s), {} suppressed; formal proof deferred: reconvergence={deferred_reconv}, attr-only gray buses={deferred_gray})",
                total_warnings,
                suppressed.len()
            ),
        )
    } else {
        (
            Verdict::Pass,
            format!(
                "CDC/RDC checks passed ({} warning(s), {} suppressed)",
                total_warnings,
                suppressed.len()
            ),
        )
    };

    let mut metrics = BTreeMap::new();
    metrics.insert("total_flops".into(), json!(setup.total_flops));
    metrics.insert("assigned_flops".into(), json!(setup.assigned_flops));
    metrics.insert("unassigned_flops".into(), json!(setup.unassigned_flops));
    metrics.insert("sync_chains".into(), json!(plan.sync_chains.len()));
    metrics.insert("sync_buses".into(), json!(plan.sync_buses.len()));
    metrics.insert(
        "gray_sync_buses".into(),
        json!(plan
            .sync_buses
            .iter()
            .filter(|b| b.structural_gray_hint)
            .count()),
    );
    metrics.insert(
        "payload_crossings".into(),
        json!(plan.payload_crossings.len()),
    );
    metrics.insert("reconvergences".into(), json!(plan.reconvergences.len()));
    if deferred_reconv > 0 {
        metrics.insert("reconvergence_deferred".into(), json!(deferred_reconv));
    }
    if deferred_gray > 0 {
        metrics.insert("gray_buses_deferred".into(), json!(deferred_gray));
    }
    metrics.insert(
        "unclassified_crossings".into(),
        json!(plan.unclassified_crossings.len()),
    );
    metrics.insert("rdc_findings".into(), json!(plan.rdc_findings.len()));
    metrics.insert("suppressed".into(), json!(suppressed.len()));
    metrics.insert("setup_ms".into(), json!(setup.elapsed_ms));
    metrics.insert("structural_ms".into(), json!(plan.structural_ms));
    if let Some(fs) = formal {
        metrics.insert(
            "formal".into(),
            json!({
                "obligations": fs.obligations,
                "proven": fs.proven,
                "bounded_pass": fs.bounded_pass,
                "counterexamples": fs.counterexamples,
                "timeouts": fs.timeouts,
                "unknown": fs.unknown,
                "tool_errors": fs.tool_errors,
                "skipped": fs.skipped,
                "equiv_classes": fs.equiv_classes,
                "equiv_reduced": fs.equiv_reduced,
                "elapsed_ms": fs.elapsed_ms,
            }),
        );
    }

    if let Some(ds) = dynamic {
        metrics.insert(
            "dynamic".into(),
            json!({
                "outcome": ds.outcome,
                "simulator": ds.simulator,
                "cycles": ds.cycles,
                "seeds_run": ds.seeds_run,
                "jitter_chains": ds.jitter_chains,
                "x_windows": ds.x_windows,
                "monitors": ds.monitors,
                "activity_hits": ds.activity_hits,
                "violations": ds.violations.len(),
                "elapsed_ms": ds.elapsed_ms,
            }),
        );
    }

    CdcReport {
        schema_version: "0.2".to_string(),
        top_module: plan.top_module.clone(),
        profile: opts.profile,
        verdict,
        reason,
        engines,
        findings: final_findings,
        suppressed,
        carried_over,
        baseline: baseline_summary,
        formal: formal.cloned(),
        dynamic: dynamic.cloned(),
        metrics,
    }
}
