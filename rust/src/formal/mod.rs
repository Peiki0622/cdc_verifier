//! Multi-clock formal proof engine (obligation generation, harness synthesis, SBY scheduling).

pub mod equiv_groups;
pub mod harness;
pub mod obligations;
pub mod sby;

use crate::config::{FormalSolver, VerifyPolicy, MAX_TIMEOUT_SEC, MIN_TIMEOUT_SEC};
use crate::ir::netlist::Netlist;
use crate::model::{CdcPlan, ClockEdge};
use crate::setup::census::SetupResult;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObligationKind {
    Gray,
    Stability,
    Pulse,
    Handshake,
    Fifo,
    Reconvergence,
}

impl ObligationKind {
    pub fn id(self) -> &'static str {
        match self {
            ObligationKind::Gray => "OBL-GRAY",
            ObligationKind::Stability => "OBL-STABILITY",
            ObligationKind::Pulse => "OBL-PULSE",
            ObligationKind::Handshake => "OBL-HANDSHAKE",
            ObligationKind::Fifo => "OBL-FIFO",
            ObligationKind::Reconvergence => "OBL-RECONV",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        Some(match s {
            "OBL-GRAY" => ObligationKind::Gray,
            "OBL-STABILITY" => ObligationKind::Stability,
            "OBL-PULSE" => ObligationKind::Pulse,
            "OBL-HANDSHAKE" => ObligationKind::Handshake,
            "OBL-FIFO" => ObligationKind::Fifo,
            "OBL-RECONV" => ObligationKind::Reconvergence,
            _ => return None,
        })
    }

    /// Rule code reported when this obligation yields a counterexample (or is left unproven).
    pub fn rule_code(self) -> &'static str {
        match self {
            ObligationKind::Gray => "CDC-004",
            ObligationKind::Stability => "CDC-012",
            ObligationKind::Pulse => "CDC-013",
            ObligationKind::Handshake => "CDC-014",
            ObligationKind::Fifo => "CDC-015",
            ObligationKind::Reconvergence => "CDC-006",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockPinProbe {
    pub bit_id: u32,
    pub edge: ClockEdge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ObligationSpec {
    Gray {
        bus_bits: Vec<u32>,
    },
    Reconvergence {
        lane_src_bits: Vec<u32>,
        dst_clk: ClockPinProbe,
    },
    PayloadStability {
        payload_bits: Vec<u32>,
        cap_en_lits: Vec<(u32, bool)>,
        dst_clk: ClockPinProbe,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clock_ratio: Option<(ClockPinProbe, Option<u32>, Option<u32>)>,
    },
    Pulse {
        src_input_port: String,
        src_input_bit: usize,
        dst_bit: u32,
        src_clk: ClockPinProbe,
        dst_clk: ClockPinProbe,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_src_per_dst: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_dst_per_src: Option<u32>,
        max_dst_latency: u32,
    },
    Fifo {
        wgray_bits: Vec<u32>,
        rgray_bits: Vec<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_occupancy: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        johnson: bool,
    },
}

/// One provable property derived from `CdcPlan` + `Netlist` (pure data; no solver state).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalObligation {
    pub id: String,
    pub kind: ObligationKind,
    pub src_domain: String,
    pub dst_domain: String,
    pub sink: String,
    pub spec: ObligationSpec,
    /// Obligations sharing `(kind, equiv_key)` share an isomorphic cutpoint cone.
    pub equiv_key: String,
    /// Exact un-cut full-cone DAG isomorphism key (used whenever cutpoint abstraction cannot prove safety).
    #[serde(default)]
    pub full_equiv_key: String,
    pub depth_hint: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

/// Honest six-state classification (plus `Skipped` for disabled obligations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormalOutcome {
    Proven,
    BoundedPass,
    Counterexample,
    Timeout,
    Unknown,
    ToolError,
    Skipped,
}

impl FormalOutcome {
    pub fn is_pass(self) -> bool {
        matches!(self, FormalOutcome::Proven | FormalOutcome::BoundedPass)
    }

    /// Not proven and not refuted: must never be silently treated as a pass.
    pub fn is_inconclusive(self) -> bool {
        matches!(
            self,
            FormalOutcome::Timeout | FormalOutcome::Unknown | FormalOutcome::ToolError
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalResult {
    pub obligation_id: String,
    pub kind: ObligationKind,
    pub src_domain: String,
    pub dst_domain: String,
    pub sink: String,
    pub outcome: FormalOutcome,
    pub engine: String,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcd: Option<String>,
    pub cover_hits: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub log_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalSummary {
    pub results: Vec<FormalResult>,
    pub obligations: usize,
    pub proven: usize,
    pub bounded_pass: usize,
    pub counterexamples: usize,
    pub timeouts: usize,
    pub unknown: usize,
    pub tool_errors: usize,
    pub skipped: usize,
    pub equiv_classes: usize,
    pub equiv_reduced: usize,
    pub elapsed_ms: u64,
}

impl FormalSummary {
    pub fn from_results(
        results: Vec<FormalResult>,
        equiv_classes: usize,
        equiv_reduced: usize,
        elapsed_ms: u64,
    ) -> Self {
        let count = |o: FormalOutcome| results.iter().filter(|r| r.outcome == o).count();
        Self {
            obligations: results.len(),
            proven: count(FormalOutcome::Proven),
            bounded_pass: count(FormalOutcome::BoundedPass),
            counterexamples: count(FormalOutcome::Counterexample),
            timeouts: count(FormalOutcome::Timeout),
            unknown: count(FormalOutcome::Unknown),
            tool_errors: count(FormalOutcome::ToolError),
            skipped: count(FormalOutcome::Skipped),
            results,
            equiv_classes,
            equiv_reduced,
            elapsed_ms,
        }
    }

    pub fn has_counterexample(&self) -> bool {
        self.counterexamples > 0
    }

    pub fn has_inconclusive(&self) -> bool {
        self.timeouts + self.unknown + self.tool_errors > 0
    }
}

#[derive(Debug, Clone)]
pub struct FormalRunOptions {
    pub gray: bool,
    pub stability: bool,
    pub pulse: bool,
    pub meta_injection: bool,
    pub solver: FormalSolver,
    pub bmc_depth: usize,
    pub min_reset_edges: u32,
    pub common_reset: bool,
    pub require_benchmark_proofs: bool,
    pub timeout_sec: u64,
    pub total_budget_sec: u64,
    pub max_workers: usize,
    pub filter_kind: Option<ObligationKind>,
    pub keep_work_dir: Option<PathBuf>,
}

impl Default for FormalRunOptions {
    fn default() -> Self {
        Self::from_policy(&VerifyPolicy::default())
    }
}

impl FormalRunOptions {
    pub fn from_policy(p: &VerifyPolicy) -> Self {
        Self {
            gray: p.enable_formal_gray,
            stability: p.enable_formal_stability,
            pulse: p.enable_formal_pulse,
            meta_injection: p.enable_meta_injection,
            solver: p.formal_solver,
            bmc_depth: p.formal_bmc_depth,
            min_reset_edges: p.formal_min_reset_edges,
            common_reset: p.formal_common_reset,
            require_benchmark_proofs: false,
            timeout_sec: p.formal_timeout_sec,
            total_budget_sec: p.formal_timeout_sec.saturating_mul(8).max(180),
            max_workers: p.max_workers.clamp(1, 3),
            filter_kind: None,
            keep_work_dir: None,
        }
    }
}

fn append_missing_benchmark_results(
    plan: &CdcPlan,
    opts: &FormalRunOptions,
    obls: &[FormalObligation],
    results: &mut Vec<FormalResult>,
) {
    if !opts.require_benchmark_proofs {
        return;
    }
    let mut counts: std::collections::HashMap<(ObligationKind, &str, &str, &str), usize> =
        std::collections::HashMap::new();
    for o in obls {
        *counts
            .entry((
                o.kind,
                o.src_domain.as_str(),
                o.dst_domain.as_str(),
                o.sink.as_str(),
            ))
            .or_insert(0) += 1;
    }
    if opts.filter_kind.is_none() || opts.filter_kind == Some(ObligationKind::Reconvergence) {
        for r in plan.reconvergences.iter().filter(|r| !r.via_mux_only) {
            let key = (
                ObligationKind::Reconvergence,
                r.src_domain.as_str(),
                r.dst_domain.as_str(),
                r.sink.as_str(),
            );
            if let Some(c) = counts.get_mut(&key).filter(|c| **c > 0) {
                *c -= 1;
            } else {
                results.push(FormalResult {
                    obligation_id: format!("OBL-RECONV:UNMAPPED:{}", r.reconv_id),
                    kind: ObligationKind::Reconvergence,
                    src_domain: r.src_domain.clone(),
                    dst_domain: r.dst_domain.clone(),
                    sink: r.sink.clone(),
                    outcome: FormalOutcome::Unknown,
                    engine: "generator".into(),
                    elapsed_ms: 0,
                    vcd: None,
                    cover_hits: 0,
                    log_tail: format!(
                        "benchmark reconvergence point `{}` failed to materialize a formal obligation",
                        r.reconv_id
                    ),
                    src_loc: r.src_loc.clone(),
                });
            }
        }
    }
    if opts.filter_kind.is_none() || opts.filter_kind == Some(ObligationKind::Gray) {
        for b in plan.sync_buses.iter().filter(|b| b.attr_only_gray_hint) {
            let key = (
                ObligationKind::Gray,
                b.src_domain.as_str(),
                b.dst_domain.as_str(),
                b.dst_base_name.as_str(),
            );
            if let Some(c) = counts.get_mut(&key).filter(|c| **c > 0) {
                *c -= 1;
            } else {
                results.push(FormalResult {
                    obligation_id: format!("OBL-GRAY:UNMAPPED:{}", b.bus_id),
                    kind: ObligationKind::Gray,
                    src_domain: b.src_domain.clone(),
                    dst_domain: b.dst_domain.clone(),
                    sink: b.dst_base_name.clone(),
                    outcome: FormalOutcome::Unknown,
                    engine: "generator".into(),
                    elapsed_ms: 0,
                    vcd: None,
                    cover_hits: 0,
                    log_tail: format!(
                        "benchmark attr-only Gray bus `{}` failed to materialize a formal obligation",
                        b.bus_id
                    ),
                    src_loc: None,
                });
            }
        }
    }
}

/// Run multi-clock formal verification end to end.
pub fn run_formal(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    opts: &FormalRunOptions,
) -> FormalSummary {
    let start = Instant::now();
    let max_budget = MAX_TIMEOUT_SEC * 8;
    let deadline_res = if !(MIN_TIMEOUT_SEC..=MAX_TIMEOUT_SEC).contains(&opts.timeout_sec) {
        Err(format!(
            "formal timeout_sec {} must be between {MIN_TIMEOUT_SEC} and {MAX_TIMEOUT_SEC}",
            opts.timeout_sec
        ))
    } else if !(1..=max_budget).contains(&opts.total_budget_sec) {
        Err(format!(
            "formal total_budget_sec {} must be between 1 and {max_budget}",
            opts.total_budget_sec
        ))
    } else {
        start
            .checked_add(Duration::from_secs(opts.total_budget_sec))
            .ok_or_else(|| {
                format!(
                    "formal total_budget_sec {} overflows Instant deadline",
                    opts.total_budget_sec
                )
            })
    };
    let deadline = match deadline_res {
        Ok(dl) => dl,
        Err(msg) => {
            return FormalSummary::from_results(
                vec![FormalResult {
                    obligation_id: "OBL-OPTS:ERROR".into(),
                    kind: opts.filter_kind.unwrap_or(ObligationKind::Reconvergence),
                    src_domain: "*".into(),
                    dst_domain: "*".into(),
                    sink: nl.top_module.clone(),
                    outcome: FormalOutcome::ToolError,
                    engine: "options".into(),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    vcd: None,
                    cover_hits: 0,
                    log_tail: msg,
                    src_loc: None,
                }],
                0,
                0,
                start.elapsed().as_millis() as u64,
            );
        }
    };
    let force_attr_gray =
        opts.require_benchmark_proofs && plan.sync_buses.iter().any(|b| b.attr_only_gray_hint);
    let obl_opts = obligations::ObligationOptions {
        gray: opts.gray || force_attr_gray,
        stability: opts.stability,
        pulse: opts.pulse,
        meta_injection: opts.meta_injection,
    };
    let (mut obls, budget_exhausted) =
        obligations::generate_obligations_until(nl, setup, plan, obl_opts, Some(deadline));
    if !opts.gray && force_attr_gray {
        obls.retain(|o| {
            o.kind != ObligationKind::Gray
                || plan.sync_buses.iter().any(|b| {
                    b.attr_only_gray_hint
                        && b.src_domain == o.src_domain
                        && b.dst_domain == o.dst_domain
                        && b.dst_base_name == o.sink
                })
        });
    }
    if let Some(fk) = opts.filter_kind {
        obls.retain(|o| o.kind == fk);
    }
    if obls.is_empty() {
        let mut missing = Vec::new();
        if budget_exhausted {
            missing.push(FormalResult {
                obligation_id: "OBL-GEN:TIMEOUT".into(),
                kind: opts.filter_kind.unwrap_or(ObligationKind::Reconvergence),
                src_domain: "*".into(),
                dst_domain: "*".into(),
                sink: nl.top_module.clone(),
                outcome: FormalOutcome::Timeout,
                engine: "generator".into(),
                elapsed_ms: start.elapsed().as_millis() as u64,
                vcd: None,
                cover_hits: 0,
                log_tail: "global formal time budget exhausted during obligation generation".into(),
                src_loc: None,
            });
        } else {
            append_missing_benchmark_results(plan, opts, &obls, &mut missing);
        }
        if !missing.is_empty() {
            return FormalSummary::from_results(missing, 0, 0, start.elapsed().as_millis() as u64);
        }
        return FormalSummary::default();
    }
    let _ = obligations::populate_equiv_keys_until(nl, setup, &mut obls, Some(deadline));
    let eq_plan = equiv_groups::build_equiv_plan(&obls);
    let (rep_results, rep_runs) =
        sby::solve_representatives(nl, setup, &obls, &eq_plan, opts, deadline);
    let actual_reduced = obls.len().saturating_sub(rep_runs);
    let mut results = equiv_groups::expand_equiv_results(&obls, &eq_plan, &rep_results);
    if !budget_exhausted {
        append_missing_benchmark_results(plan, opts, &obls, &mut results);
    } else {
        results.push(FormalResult {
            obligation_id: "OBL-GEN:TIMEOUT".into(),
            kind: opts.filter_kind.unwrap_or(ObligationKind::Reconvergence),
            src_domain: "*".into(),
            dst_domain: "*".into(),
            sink: nl.top_module.clone(),
            outcome: FormalOutcome::Timeout,
            engine: "generator".into(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            vcd: None,
            cover_hits: 0,
            log_tail: "global formal time budget exhausted during obligation generation".into(),
            src_loc: None,
        });
    }
    FormalSummary::from_results(
        results,
        eq_plan.num_classes,
        actual_reduced,
        start.elapsed().as_millis() as u64,
    )
}
