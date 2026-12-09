//! Library-level lint pipeline shared by the CLI and the qualification corpus runner.

use crate::config::{CdcConfig, ParamValue};
use crate::dynamic::{run_dynamic, DynamicRunOptions};
use crate::eda::yosys::{elaborate_rtl, ElaborateOptions, FrontendKind};
use crate::formal::{run_formal, FormalRunOptions};
use crate::ir::netlist::Netlist;
use crate::model::{CdcPlan, CdcReport, RunProfile};
use crate::pipeline::baseline::BaselineFilter;
use crate::pipeline::verdict::{synthesize_full_report, VerdictOptions};
use crate::pipeline::waiver::WaiverEngine;
use crate::setup::census::{run_setup, SetupOptions, SetupResult};
use crate::setup::sdc::SdcConstraints;
use crate::structural::classifier::run_structural_analysis;
use crate::structural::sync_detect::StructuralOptions;
use indexmap::IndexMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

/// Fully-resolved inputs of one lint run.
#[derive(Debug, Clone)]
pub struct LintRequest {
    pub top: Option<String>,
    pub netlist_json: Option<PathBuf>,
    pub rtl_files: Vec<PathBuf>,
    pub filelist: Option<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub defines: Vec<String>,
    /// Explicit parameter overrides layered on top of `config.parameters` at elaboration.
    pub parameters: IndexMap<String, ParamValue>,
    pub frontend: FrontendKind,
    pub slang_flags: Vec<String>,
    pub config: Option<CdcConfig>,
    pub sdc: Option<SdcConstraints>,
    pub profile: RunProfile,
    pub strict: bool,
    pub defer_reconvergence: bool,
    pub min_sync_stages: Option<usize>,
    pub raw_multibit_limit: Option<usize>,
    pub sync_primitives: Vec<String>,
    pub clock_trace_depth: usize,
    pub keep_json: Option<PathBuf>,
    pub timeout_sec: u64,
    pub formal: Option<FormalRunOptions>,
    pub dynamic: Option<DynamicRunOptions>,
}

impl Default for LintRequest {
    fn default() -> Self {
        Self {
            top: None,
            netlist_json: None,
            rtl_files: Vec::new(),
            filelist: None,
            include_dirs: Vec::new(),
            defines: Vec::new(),
            parameters: IndexMap::new(),
            frontend: FrontendKind::Auto,
            slang_flags: Vec::new(),
            config: None,
            sdc: None,
            profile: RunProfile::Engineer,
            strict: false,
            defer_reconvergence: false,
            min_sync_stages: None,
            raw_multibit_limit: None,
            sync_primitives: Vec::new(),
            clock_trace_depth: 16,
            keep_json: None,
            timeout_sec: 120,
            formal: None,
            dynamic: None,
        }
    }
}

/// All intermediate products of a lint run.
pub struct LintOutcome {
    pub netlist: Netlist,
    pub setup: SetupResult,
    pub plan: CdcPlan,
    pub report: CdcReport,
    pub frontend_used: String,
    pub elab_ms: u64,
    pub load_ms: u64,
}

/// Parse a single `-G NAME=VALUE` CLI parameter override.
pub fn parse_cli_param(kv: &str) -> Result<(String, ParamValue), String> {
    let Some((raw_k, v)) = kv.split_once('=') else {
        return Err(format!(
            "invalid `-G` parameter `{kv}`: expected `NAME=VALUE`"
        ));
    };
    let name = raw_k.trim();
    let valid_ident = !name.is_empty()
        && name.chars().enumerate().all(|(i, c)| {
            c == '_' || c.is_ascii_alphabetic() || (i > 0 && (c.is_ascii_digit() || c == '$'))
        });
    if !valid_ident {
        return Err(format!(
            "invalid parameter name `{name}` in `{kv}`: expected identifier `NAME=VALUE`"
        ));
    }
    let parsed = if let Ok(i) = v.parse::<i64>() {
        ParamValue::Int(i)
    } else {
        ParamValue::Str(v.to_string())
    };
    Ok((name.to_string(), parsed))
}

/// Parse `-G NAME=VALUE` CLI parameter overrides into an ordered map.
pub fn parse_cli_params(cli_params: &[String]) -> Result<IndexMap<String, ParamValue>, String> {
    let mut parameters = IndexMap::with_capacity(cli_params.len());
    for kv in cli_params {
        let (k, v) = parse_cli_param(kv)?;
        parameters.insert(k, v);
    }
    Ok(parameters)
}

/// Elaborate (or load) the netlist. Returns `(netlist, elab_ms, load_ms, frontend_used)`.
pub fn load_or_elaborate(req: &LintRequest) -> Result<(Netlist, u64, u64, String), String> {
    let _ = structural_options(req)?;
    let effective_top = req
        .top
        .clone()
        .or_else(|| req.config.as_ref().map(|c| c.top_module.clone()));
    let _tmp_guard;
    let (json_to_load, elab_ms, frontend_used) = if let Some(ref existing) = req.netlist_json {
        _tmp_guard = None;
        (existing.clone(), 0u64, "pre-elaborated-json".to_string())
    } else {
        let Some(ref top_name) = effective_top else {
            return Err("--top is required when elaborating RTL without --config".into());
        };
        let tmp = tempfile::Builder::new()
            .prefix("cdc-verify-")
            .tempdir()
            .map_err(|e| format!("failed to create temp dir: {e}"))?;
        let mut effective_params = req
            .config
            .as_ref()
            .map(|c| c.parameters.clone())
            .unwrap_or_default();
        effective_params.extend(req.parameters.clone());
        let opts = ElaborateOptions {
            top_module: top_name.clone(),
            rtl_files: req.rtl_files.clone(),
            filelist: req.filelist.clone(),
            include_dirs: req.include_dirs.clone(),
            defines: req.defines.clone(),
            parameters: effective_params,
            frontend: req.frontend,
            slang_flags: req.slang_flags.clone(),
            yosys_bin: None,
            slang_plugin: None,
            emit_rtlil: false,
            timeout_sec: req.timeout_sec,
        };
        let artifacts = elaborate_rtl(&opts, tmp.path()).map_err(|e| e.to_string())?;
        if let Some(ref dest) = req.keep_json {
            fs::copy(&artifacts.json_path, dest)
                .map_err(|e| format!("failed to copy netlist JSON to `{}`: {e}", dest.display()))?;
        }
        let path = artifacts.json_path.clone();
        _tmp_guard = Some(tmp);
        (path, artifacts.elapsed_ms, artifacts.frontend_used)
    };

    let load_start = Instant::now();
    let nl = Netlist::from_yosys_json_file(&json_to_load, effective_top.as_deref())
        .map_err(|e| e.to_string())?;
    Ok((
        nl,
        elab_ms,
        load_start.elapsed().as_millis() as u64,
        frontend_used,
    ))
}

pub fn validate_structural_options(opts: &StructuralOptions) -> Result<(), String> {
    if opts.min_sync_stages < 2 {
        return Err(format!(
            "min_sync_stages must be >= 2 (got {})",
            opts.min_sync_stages
        ));
    }
    if opts.raw_multibit_limit < 2 {
        return Err(format!(
            "raw_multibit_limit must be >= 2 (got {})",
            opts.raw_multibit_limit
        ));
    }
    Ok(())
}

/// Resolve and validate structural options from request + config defaults.
pub fn structural_options(req: &LintRequest) -> Result<StructuralOptions, String> {
    let min_sync_stages = req
        .min_sync_stages
        .or_else(|| req.config.as_ref().map(|c| c.policy.min_sync_stages))
        .unwrap_or(2);
    let raw_multibit_limit = req
        .raw_multibit_limit
        .or_else(|| req.config.as_ref().map(|c| c.policy.raw_multibit_limit))
        .unwrap_or(8);
    let allow_vendor_cdc_primitives = req
        .config
        .as_ref()
        .map(|c| c.policy.allow_vendor_cdc_primitives)
        .unwrap_or(true);
    let opts = StructuralOptions {
        profile: req.profile,
        min_sync_stages,
        raw_multibit_limit,
        sync_primitives: req.sync_primitives.clone(),
        allow_vendor_cdc_primitives,
        ..StructuralOptions::default()
    };
    validate_structural_options(&opts)?;
    Ok(opts)
}

/// Run setup, structural, optional formal/dynamic, and verdict synthesis on an elaborated netlist.
pub fn run_lint_on_netlist(
    nl: &Netlist,
    req: &LintRequest,
    waivers: Option<&WaiverEngine>,
    baseline: Option<&BaselineFilter>,
) -> Result<(SetupResult, CdcPlan, CdcReport), String> {
    if req.profile == RunProfile::Engineer {
        if let Some(b) = baseline {
            b.check_top_module(&nl.top_module)
                .map_err(|e| e.to_string())?;
        }
    }
    let struct_opts = structural_options(req)?;
    let setup = run_setup(
        nl,
        req.config.as_ref(),
        req.sdc.as_ref(),
        SetupOptions {
            profile: req.profile,
            clock_trace_depth: req.clock_trace_depth,
        },
    );
    let plan = run_structural_analysis(nl, &setup, &struct_opts);
    let formal_summary = req.formal.as_ref().map(|fopts| {
        let mut eff = fopts.clone();
        if req.profile == RunProfile::Benchmark {
            eff.require_benchmark_proofs = true;
        }
        run_formal(nl, &setup, &plan, &eff)
    });
    let dynamic_summary = req
        .dynamic
        .as_ref()
        .map(|dopts| run_dynamic(nl, &setup, &plan, formal_summary.as_ref(), dopts));
    let report = synthesize_full_report(
        &setup.summary,
        &plan,
        formal_summary.as_ref(),
        dynamic_summary.as_ref(),
        waivers,
        baseline,
        VerdictOptions {
            profile: req.profile,
            strict: req.strict,
            report_reconvergence: !(req.defer_reconvergence
                && req.profile == RunProfile::Benchmark
                && formal_summary.is_none()),
        },
    );
    Ok((setup, plan, report))
}

/// Execute the end-to-end lint pipeline.
pub fn run_lint(
    req: &LintRequest,
    waivers: Option<&WaiverEngine>,
    baseline: Option<&BaselineFilter>,
) -> Result<LintOutcome, String> {
    let (nl, elab_ms, load_ms, frontend_used) = load_or_elaborate(req)?;
    let (setup, plan, report) = run_lint_on_netlist(&nl, req, waivers, baseline)?;
    Ok(LintOutcome {
        netlist: nl,
        setup,
        plan,
        report,
        frontend_used,
        elab_ms,
        load_ms,
    })
}
