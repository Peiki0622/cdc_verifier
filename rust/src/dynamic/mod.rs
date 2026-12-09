//! Netlist-level dynamic metastability (`0/1`-cycle jitter) & transition-window `X` engine.

pub mod instrument;
pub mod monitor;
pub mod sim;

use crate::config::{DynamicSimulator, VerifyPolicy};
use crate::formal::obligations::{generate_obligations, ObligationOptions};
use crate::formal::{FormalOutcome, FormalSummary};
use crate::ir::netlist::Netlist;
use crate::model::CdcPlan;
use crate::setup::census::SetupResult;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicOutcome {
    Pass,
    Fail,
    Timeout,
    ToolError,
    Skipped,
}

impl DynamicOutcome {
    pub fn is_inconclusive(self) -> bool {
        matches!(self, DynamicOutcome::Timeout | DynamicOutcome::ToolError)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicViolation {
    pub rule_code: String,
    pub monitor_id: String,
    pub src_domain: String,
    pub dst_domain: String,
    pub sink: String,
    pub seed: u32,
    pub sim_time: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_loc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicSummary {
    pub outcome: DynamicOutcome,
    pub simulator: String,
    pub cycles: usize,
    pub seeds_run: usize,
    pub jitter_chains: usize,
    pub x_windows: usize,
    pub monitors: usize,
    pub activity_hits: usize,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub covered_obligations: BTreeSet<String>,
    pub violations: Vec<DynamicViolation>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub log_tail: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct DynamicRunOptions {
    pub simulator: DynamicSimulator,
    pub cycles: usize,
    pub seeds: usize,
    pub seed_base: u32,
    pub timeout_sec: u64,
    pub enable_jitter: bool,
    pub enable_x_injection: bool,
    pub enable_pulse: bool,
    pub dynamic_all: bool,
    pub tb_cmd: Option<String>,
    pub keep_work_dir: Option<PathBuf>,
}

impl Default for DynamicRunOptions {
    fn default() -> Self {
        Self::from_policy(&VerifyPolicy::default())
    }
}

impl DynamicRunOptions {
    pub fn from_policy(p: &VerifyPolicy) -> Self {
        Self {
            simulator: p.dynamic_simulator,
            cycles: p.dynamic_cycles,
            seeds: p.dynamic_seeds,
            seed_base: 1,
            timeout_sec: p.dynamic_timeout_sec,
            enable_jitter: p.enable_meta_injection,
            enable_x_injection: true,
            enable_pulse: p.enable_formal_pulse,
            dynamic_all: false,
            tb_cmd: None,
            keep_work_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InjectOptions {
    pub enable_jitter: bool,
    pub enable_x_injection: bool,
    pub embed_monitors: bool,
    pub enable_pulse: bool,
    pub out_verilog: PathBuf,
    pub emit_monitors: Option<PathBuf>,
    pub timeout_sec: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InjectReport {
    pub top_module: String,
    pub out_verilog: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitors_verilog: Option<PathBuf>,
    pub jitter_chains: usize,
    pub x_windows: usize,
    pub x_check_flops: usize,
    pub monitors: usize,
    pub elapsed_ms: u64,
}

/// Deterministic 32-bit non-zero FNV-1a salt so distinct CDC elements get uncorrelated LFSR streams.
pub(crate) fn fnv1a_salt(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in s.as_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h | 1
}

/// Emit standalone instrumented Verilog netlist (and optional standalone monitor definitions).
pub fn run_inject(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    opts: &InjectOptions,
) -> Result<InjectReport, String> {
    let t0 = Instant::now();
    let obls = if opts.embed_monitors || opts.emit_monitors.is_some() {
        generate_obligations(
            nl,
            setup,
            plan,
            ObligationOptions {
                gray: true,
                stability: true,
                pulse: opts.enable_pulse,
                meta_injection: opts.enable_jitter,
            },
        )
    } else {
        Vec::new()
    };
    let stats = instrument::instrument_netlist(
        nl,
        setup,
        plan,
        if opts.embed_monitors { &obls } else { &[] },
        opts.enable_jitter,
        opts.enable_x_injection,
        &opts.out_verilog,
        opts.emit_monitors.as_deref().map(|p| (p, obls.as_slice())),
        opts.timeout_sec,
    )?;
    Ok(InjectReport {
        top_module: nl.top_module.clone(),
        out_verilog: opts.out_verilog.clone(),
        monitors_verilog: opts.emit_monitors.clone(),
        jitter_chains: stats.jitter_chains,
        x_windows: stats.x_windows,
        x_check_flops: stats.x_check_flops,
        monitors: if opts.embed_monitors {
            stats.monitors
        } else {
            stats.standalone_monitors
        },
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

/// Execute dynamic metastability and transition-window `X` simulation.
pub fn run_dynamic(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    formal: Option<&FormalSummary>,
    opts: &DynamicRunOptions,
) -> DynamicSummary {
    let t0 = Instant::now();
    let mut obls = generate_obligations(
        nl,
        setup,
        plan,
        ObligationOptions {
            gray: true,
            stability: true,
            pulse: opts.enable_pulse,
            meta_injection: opts.enable_jitter,
        },
    );
    // Focus dynamic monitors on obligations not already proven unboundedly, unless `--dynamic-all` is set.
    if let (Some(fs), false) = (formal, opts.dynamic_all) {
        let proven_ids: std::collections::HashSet<&str> = fs
            .results
            .iter()
            .filter(|r| r.outcome == FormalOutcome::Proven)
            .map(|r| r.obligation_id.as_str())
            .collect();
        obls.retain(|o| !proven_ids.contains(o.id.as_str()));
    }

    sim::execute_simulation(nl, setup, plan, &obls, opts, t0)
}
