//! `cdc-verify` — CLI entry point for open-source EDA CDC/RDC verification.

use cdc_verifier::config::{
    CdcConfig, DynamicSimulator, FormalSolver, MAX_BMC_DEPTH, MAX_TIMEOUT_SEC, MIN_BMC_DEPTH,
    MIN_TIMEOUT_SEC,
};
use cdc_verifier::corpus::discover_cases;
use cdc_verifier::corpus::runner::{
    format_markdown_report, format_report, run_corpus, summarize, RunnerOptions,
};
use cdc_verifier::dynamic::{run_inject, DynamicRunOptions, InjectOptions};
use cdc_verifier::eda::toolchain::discover_toolchain;
use cdc_verifier::eda::yosys::FrontendKind;
use cdc_verifier::formal::{run_formal, FormalRunOptions, ObligationKind};
use cdc_verifier::model::{RunProfile, Severity, Verdict};
use cdc_verifier::pipeline::baseline::BaselineFilter;
use cdc_verifier::pipeline::report::{
    format_dot, format_markdown, format_sarif, format_stage_error, format_stage_report, format_text,
};
use cdc_verifier::pipeline::run::{
    load_or_elaborate, parse_cli_param, parse_cli_params, run_lint, structural_options,
    LintOutcome, LintRequest,
};
use cdc_verifier::pipeline::waiver::{generate_waiver_template, WaiverEngine};
use cdc_verifier::setup::census::{run_setup, SetupOptions};
use cdc_verifier::setup::sdc::SdcConstraints;
use cdc_verifier::structural::classifier::run_structural_analysis;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "cdc-verify",
    version,
    about = "High-performance open-source EDA CDC/RDC verification engine"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliFrontend {
    Auto,
    Slang,
    Verilog,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliProfile {
    Engineer,
    Benchmark,
}

#[derive(Clone, Copy, ValueEnum)]
enum SetupFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum LintFormat {
    Text,
    Json,
    Sarif,
    Md,
}

#[derive(Args)]
struct DesignInputArgs {
    /// Top module name (optional if given in --config or uniquely marked in --netlist)
    #[arg(long)]
    top: Option<String>,

    /// Pre-elaborated Yosys JSON netlist (skips Yosys elaboration)
    #[arg(long)]
    netlist: Option<PathBuf>,

    /// Filelist (.f) resolved relative to the filelist's own directory
    #[arg(short = 'F', long = "filelist")]
    filelist: Option<PathBuf>,

    /// Include search directories
    #[arg(short = 'I', long = "incdir")]
    include_dirs: Vec<PathBuf>,

    /// Preprocessor defines (KEY or KEY=VAL)
    #[arg(short = 'D', long = "define")]
    defines: Vec<String>,

    /// Top-level parameter overrides (NAME=VALUE)
    #[arg(short = 'G', long = "param", value_parser = validate_cli_param)]
    params: Vec<String>,

    /// Declarative *.cdc.json configuration file
    #[arg(long)]
    config: Option<PathBuf>,

    /// SDC constraint file
    #[arg(long)]
    sdc: Option<PathBuf>,

    /// Elaboration frontend
    #[arg(long, value_enum, default_value_t = CliFrontend::Auto)]
    frontend: CliFrontend,

    /// Extra `read_slang` flag (repeatable, e.g. `--slang-flag=--allow-toplevel-iface-ports`)
    #[arg(long = "slang-flag", allow_hyphen_values = true)]
    slang_flags: Vec<String>,

    /// Positional Verilog / SystemVerilog source files
    rtl_files: Vec<PathBuf>,
}

#[derive(Args)]
struct SetupArgs {
    #[command(flatten)]
    input: DesignInputArgs,

    /// Execution profile (engineer allows warnings; benchmark enforces strict gating)
    #[arg(long, value_enum, default_value_t = CliProfile::Engineer)]
    profile: CliProfile,

    /// Maximum hop budget when tracing FF clock pins back to clock roots
    #[arg(long, default_value_t = 16)]
    clock_trace_depth: usize,

    /// Optional path to keep the elaborated Yosys JSON netlist
    #[arg(long)]
    keep_json: Option<PathBuf>,

    /// Optional path to emit structured domain map JSON
    #[arg(long)]
    emit_domain_map: Option<PathBuf>,

    /// Report output format
    #[arg(long, value_enum, default_value_t = SetupFormat::Text)]
    format: SetupFormat,
}

#[derive(Args)]
struct LintArgs {
    #[command(flatten)]
    input: DesignInputArgs,

    /// External YAML waiver file (engineer profile only)
    #[arg(long)]
    waivers: Option<PathBuf>,

    /// Prior cdc_report.json for incremental PR regression diffing (engineer profile only)
    #[arg(long)]
    baseline: Option<PathBuf>,

    /// Promote all Warning findings to Error
    #[arg(long, default_value_t = false)]
    strict: bool,

    /// Execution profile (engineer vs strict benchmark)
    #[arg(long, value_enum, default_value_t = CliProfile::Engineer)]
    profile: CliProfile,

    /// Minimum required synchronizer FF stages (>= 2; overrides config if specified)
    #[arg(long, value_parser = parse_min_two)]
    min_sync_stages: Option<usize>,

    /// Width threshold for wide-bus CDC-004 diagnostic detail (>= 2; all non-Gray multi-bit sync buses emit CDC-004)
    #[arg(long, value_parser = parse_min_two)]
    raw_multibit_limit: Option<usize>,

    /// Register site-local CDC synchronizer primitive module name (repeatable)
    #[arg(long = "sync-primitive")]
    sync_primitives: Vec<String>,

    /// Maximum hop budget when tracing FF clock pins back to clock roots
    #[arg(long, default_value_t = 16)]
    clock_trace_depth: usize,

    /// Optional path to keep the elaborated Yosys JSON netlist
    #[arg(long)]
    keep_json: Option<PathBuf>,

    /// Optional path to emit structured domain map JSON
    #[arg(long)]
    emit_domain_map: Option<PathBuf>,

    /// Optional path to emit structural CdcPlan JSON
    #[arg(long)]
    emit_plan: Option<PathBuf>,

    /// Optional path to emit Graphviz DOT domain-crossing graph
    #[arg(long)]
    emit_dot: Option<PathBuf>,

    /// Optional path to generate editable YAML waiver template for current findings
    #[arg(long)]
    emit_waiver_template: Option<PathBuf>,

    /// Optional path to emit structured pipeline `stage_reports/<stage>.json`
    #[arg(long)]
    emit_stage_report: Option<PathBuf>,

    /// Stage name when `--emit-stage-report` is used
    #[arg(long, default_value = "cdc")]
    stage_name: String,

    /// Check point ID when `--emit-stage-report` is used
    #[arg(long, default_value = "CDC-XRAY")]
    stage_point_id: String,

    /// Clause/feature tag when `--emit-stage-report` is used
    #[arg(long, default_value = "SYN-002")]
    stage_feature: String,

    /// Defer Benchmark formal-only proof checks (CDC-006 reconvergence and attr-only Gray hints) to a downstream formal stage
    #[arg(long, default_value_t = false)]
    defer_reconvergence: bool,

    /// Report output format
    #[arg(long, value_enum, default_value_t = LintFormat::Text)]
    format: LintFormat,

    /// Write formatted report to file instead of stdout
    #[arg(short = 'o', long)]
    output: Option<PathBuf>,

    /// Run multi-clock formal verification (SymbiYosys + Bitwuzla/Z3)
    #[arg(long, default_value_t = false)]
    formal: bool,

    /// Run dynamic metastability and transition-window X simulation
    #[arg(long, default_value_t = false)]
    dynamic: bool,

    /// Keep all dynamic obligation monitors active even when formally proven
    #[arg(long, default_value_t = false)]
    dynamic_all: bool,

    /// Dynamic simulator backend (`auto` | `iverilog` | `verilator`)
    #[arg(long, value_enum)]
    sim: Option<CliSim>,

    /// Clock cycles per seed in auto-generated dynamic testbench
    #[arg(long)]
    cycles: Option<usize>,

    /// Number of deterministic LFSR seeds to run during dynamic simulation
    #[arg(long)]
    seeds: Option<usize>,

    /// Initial LFSR seed (`+cdc_meta_seed`) for dynamic simulation reproduction
    #[arg(long)]
    seed_base: Option<u32>,

    /// External testbench command for dynamic simulation (`CDC_INSTRUMENTED_SV` & `CDC_META_SEED` exported)
    #[arg(long)]
    tb_cmd: Option<String>,

    /// Enable OBL-PULSE fast-to-slow pulse checks during `--formal` / `--dynamic`
    #[arg(long, default_value_t = false)]
    enable_pulse: bool,

    /// Keep SBY/simulation work directories and VCD witnesses under this directory
    #[arg(long)]
    keep_work: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliSim {
    Auto,
    Iverilog,
    Verilator,
}

#[derive(Args)]
struct InjectArgs {
    #[command(flatten)]
    input: DesignInputArgs,

    /// Output path for the CDC-instrumented SystemVerilog netlist
    #[arg(short = 'o', long)]
    output: PathBuf,

    /// Optional path to also emit standalone protocol monitor modules
    #[arg(long)]
    emit_monitors: Option<PathBuf>,

    /// Disable stage-1 0/1-cycle synchronizer jitter injection
    #[arg(long, default_value_t = false)]
    no_jitter: bool,

    /// Disable 4-state transition-window `1'bx` injection
    #[arg(long, default_value_t = false)]
    no_x_inject: bool,

    /// Omit embedded protocol monitor instances inside the instrumented top module
    #[arg(long, default_value_t = false)]
    no_embed_monitors: bool,

    /// Include OBL-PULSE monitors
    #[arg(long, default_value_t = false)]
    enable_pulse: bool,

    /// Write JSON summary of injected elements to stdout
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliSolver {
    Bitwuzla,
    Z3,
}

#[derive(Args)]
struct ProveArgs {
    #[command(flatten)]
    input: DesignInputArgs,

    #[arg(long, value_enum, default_value_t = CliProfile::Engineer)]
    profile: CliProfile,

    /// Filter to a single obligation kind (e.g. OBL-GRAY, OBL-RECONV, OBL-FIFO, OBL-PULSE, OBL-HANDSHAKE, OBL-STABILITY)
    #[arg(long)]
    obligation: Option<String>,

    #[arg(long, value_enum)]
    solver: Option<CliSolver>,

    #[arg(long)]
    bmc_depth: Option<usize>,

    #[arg(long)]
    timeout: Option<u64>,

    #[arg(long)]
    jobs: Option<usize>,

    /// Explicitly enable OBL-PULSE obligations
    #[arg(long, default_value_t = false)]
    enable_pulse: bool,

    /// Keep SBY work directories and counterexample VCDs under this path
    #[arg(long)]
    keep_work: Option<PathBuf>,

    /// Write structured JSON summary of formal obligations & outcomes
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Probe installed open-source EDA tools (yosys, yosys-slang, sby, bitwuzla, z3, iverilog, verilator, slang)
    Doctor,

    /// Validate a declarative *.cdc.json configuration file
    ValidateConfig { config: PathBuf },

    /// Audit clock/reset trees, Flop Census, and SETUP-001..005 rules
    Setup(Box<SetupArgs>),

    /// Run structural CDC & RDC analysis (with optional formal/dynamic checks, waivers, baseline, and reports)
    Lint(Box<LintArgs>),

    /// Analyze a pre-elaborated Yosys JSON netlist directly (alias for `lint --netlist`)
    Analyze(Box<LintArgs>),

    /// Run multi-clock formal proofs (SymbiYosys + Bitwuzla/Z3) on CDC obligations
    Prove(Box<ProveArgs>),

    /// Emit a drop-in CDC-instrumented SystemVerilog netlist (`0/1` sync jitter + 4-state `X` window + monitors)
    Inject(Box<InjectArgs>),

    /// Run closed-loop structural, formal, and dynamic CDC/RDC verification
    Verify(Box<LintArgs>),

    /// Run the bidirectional qualification corpus (FP/FN/precision gates)
    Qualify(QualifyArgs),
}

#[derive(Args)]
struct QualifyArgs {
    /// Corpus root directory (every `case.json` beneath it is a case)
    #[arg(long, default_value = "corpus")]
    corpus: PathBuf,

    /// Only run cases whose ID matches this glob
    #[arg(long)]
    filter: Option<String>,

    /// Worker threads (capped at 3)
    #[arg(long, default_value_t = 3)]
    jobs: usize,

    /// Per-case elaboration timeout in seconds
    #[arg(long, default_value_t = 60)]
    timeout: u64,

    /// Minimum aggregate rule precision on external cases
    #[arg(long, default_value_t = 0.90, value_parser = parse_unit_interval)]
    min_external_precision: f64,

    /// Also list skipped cases with their skip reasons
    #[arg(long, default_value_t = false)]
    verbose: bool,

    /// Write per-case outcomes + summary as JSON
    #[arg(long)]
    json: Option<PathBuf>,

    /// Write Markdown qualification report to file
    #[arg(long)]
    report: Option<PathBuf>,

    /// Run only the formal-qualified subset (`expect.formal`)
    #[arg(long, default_value_t = false)]
    formal: bool,

    /// Run only the dynamic-qualified subset (`expect.dynamic`)
    #[arg(long, default_value_t = false)]
    dynamic: bool,
}

fn validate_cli_param(s: &str) -> Result<String, String> {
    parse_cli_param(s).map(|_| s.to_string())
}

fn parse_unit_interval(s: &str) -> Result<f64, String> {
    let v: f64 = s
        .parse()
        .map_err(|_| format!("invalid float `{s}` (expected finite number in 0.0..=1.0)"))?;
    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
        return Err(format!(
            "value `{s}` out of range: expected finite number in 0.0..=1.0"
        ));
    }
    Ok(v)
}

fn cmd_doctor() -> ExitCode {
    let tools = discover_toolchain();
    let missing_required = tools.values().any(|t| t.required && !t.available);
    println!("{}", serde_json::to_string_pretty(&tools).unwrap());
    if missing_required {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_validate_config(path: PathBuf) -> ExitCode {
    match CdcConfig::load(&path) {
        Ok(cfg) => {
            let out = json!({
                "valid": true,
                "top_module": cfg.top_module,
                "mode": cfg.mode,
                "domains": cfg.all_domains(),
                "reset_ports": cfg.reset_ports().into_iter().collect::<Vec<_>>(),
                "formal_solver": cfg.policy.formal_solver,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

fn parse_min_two(raw: &str) -> Result<usize, String> {
    let n: usize = raw
        .parse()
        .map_err(|e| format!("invalid integer `{raw}`: {e}"))?;
    if n < 2 {
        return Err(format!("value must be >= 2 (got {n})"));
    }
    Ok(n)
}

fn cli_frontend(f: CliFrontend) -> FrontendKind {
    match f {
        CliFrontend::Auto => FrontendKind::Auto,
        CliFrontend::Slang => FrontendKind::Slang,
        CliFrontend::Verilog => FrontendKind::Verilog,
    }
}

fn cli_profile(p: CliProfile) -> RunProfile {
    match p {
        CliProfile::Engineer => RunProfile::Engineer,
        CliProfile::Benchmark => RunProfile::Benchmark,
    }
}

impl DesignInputArgs {
    fn load_base_request(&self, profile: RunProfile) -> Result<LintRequest, String> {
        let config = match self.config {
            Some(ref p) => Some(CdcConfig::load(p).map_err(|e| e.to_string())?),
            None => None,
        };
        let sdc = match self.sdc {
            Some(ref p) => Some(SdcConstraints::load(p).map_err(|e| e.to_string())?),
            None => None,
        };
        let parameters = parse_cli_params(&self.params)?;
        Ok(LintRequest {
            top: self.top.clone(),
            netlist_json: self.netlist.clone(),
            rtl_files: self.rtl_files.clone(),
            filelist: self.filelist.clone(),
            include_dirs: self.include_dirs.clone(),
            defines: self.defines.clone(),
            parameters,
            frontend: cli_frontend(self.frontend),
            slang_flags: self.slang_flags.clone(),
            config,
            sdc,
            profile,
            ..LintRequest::default()
        })
    }
}

type StructuralContext = (
    LintRequest,
    cdc_verifier::ir::netlist::Netlist,
    cdc_verifier::setup::census::SetupResult,
    cdc_verifier::model::CdcPlan,
    u64,
    u64,
    String,
);

fn load_structural_context(
    input: &DesignInputArgs,
    profile: RunProfile,
) -> Result<StructuralContext, String> {
    let req = input.load_base_request(profile)?;
    let (nl, elab_ms, load_ms, frontend_used) = load_or_elaborate(&req)?;
    let setup = run_setup(
        &nl,
        req.config.as_ref(),
        req.sdc.as_ref(),
        SetupOptions {
            profile,
            clock_trace_depth: req.clock_trace_depth,
        },
    );
    let plan = run_structural_analysis(&nl, &setup, &structural_options(&req)?);
    Ok((req, nl, setup, plan, elab_ms, load_ms, frontend_used))
}

fn cmd_setup(args: SetupArgs) -> ExitCode {
    let run_profile = cli_profile(args.profile);
    let mut req = match args.input.load_base_request(run_profile) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    req.clock_trace_depth = args.clock_trace_depth;
    req.keep_json = args.keep_json.clone();
    let (nl, elab_ms, load_ms, frontend_used) = match load_or_elaborate(&req) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    let res = run_setup(
        &nl,
        req.config.as_ref(),
        req.sdc.as_ref(),
        SetupOptions {
            profile: run_profile,
            clock_trace_depth: args.clock_trace_depth,
        },
    );

    if let Some(ref out_path) = args.emit_domain_map {
        let export = res.to_domain_map_export(&nl);
        if let Err(e) = fs::write(out_path, serde_json::to_string_pretty(&export).unwrap()) {
            eprintln!(
                "error: failed to write domain map `{}`: {e}",
                out_path.display()
            );
            return ExitCode::from(2);
        }
    }

    match args.format {
        SetupFormat::Json => {
            let payload = json!({
                "frontend": frontend_used,
                "elaborate_ms": elab_ms,
                "load_ir_ms": load_ms,
                "setup": res.summary,
            });
            println!("{}", serde_json::to_string_pretty(&payload).unwrap());
        }
        SetupFormat::Text => {
            let s = &res.summary;
            println!("=== CDC Setup & Flop Census: {} ===", s.top_module);
            println!(
                "Frontend: {} (elab {} ms, IR load {} ms, setup {} ms)",
                frontend_used, elab_ms, load_ms, s.elapsed_ms
            );
            println!(
                "Netlist : {} cells, {} wires ({} bits), {} memories, {} latches, {} blackboxes",
                s.total_cells,
                s.total_wires,
                s.total_wire_bits,
                s.total_memories,
                s.total_latches,
                s.total_blackboxes
            );
            println!(
                "Flops   : {} total | {} assigned | {} unassigned | {} multi-clock | {} reset-sync chains",
                s.total_flops,
                s.assigned_flops,
                s.unassigned_flops,
                s.multi_clock_flops,
                s.reset_sync_chains
            );
            if !s.flops_by_domain.is_empty() {
                println!("Clock Domains:");
                for (dom, cnt) in &s.flops_by_domain {
                    println!("  {:<16} {:>6} FFs", dom, cnt);
                }
            }
            if !s.flops_by_reset.is_empty() {
                println!("Reset Distribution:");
                for (rst, cnt) in &s.flops_by_reset {
                    println!("  {:<28} {:>6} FFs", rst, cnt);
                }
            }
            if !s.findings.is_empty() {
                println!("Setup Findings ({}):", s.findings.len());
                for f in &s.findings {
                    let sev = match f.severity {
                        Severity::Error => "ERROR",
                        Severity::Warning => "WARN ",
                        Severity::Info => "INFO ",
                    };
                    let loc = f
                        .src_loc
                        .as_deref()
                        .map(|l| format!(" @ {l}"))
                        .unwrap_or_default();
                    println!("  [{sev}] [{}] {}{}: {}", f.code, f.sink, loc, f.detail);
                }
            } else {
                println!("Setup Findings: 0 (100% clean coverage)");
            }
        }
    }

    if res.has_blocking_errors() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn emit_stage_err_if_requested(args: &LintArgs, msg: &str) -> ExitCode {
    eprintln!("error: {msg}");
    if let Some(ref sr_path) = args.emit_stage_report {
        if let Some(parent) = sr_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(sr_path, format_stage_error(&args.stage_name, msg));
    }
    ExitCode::from(2)
}

fn cmd_lint(args: LintArgs, require_netlist: bool) -> ExitCode {
    if require_netlist && args.input.netlist.is_none() {
        return emit_stage_err_if_requested(&args, "`analyze` requires `--netlist <design.json>`");
    }

    let run_profile = cli_profile(args.profile);
    let mut req = match args.input.load_base_request(run_profile) {
        Ok(r) => r,
        Err(e) => return emit_stage_err_if_requested(&args, &e),
    };
    let waivers = match (run_profile, args.waivers.as_ref()) {
        (RunProfile::Engineer, Some(p)) => match WaiverEngine::load(p) {
            Ok(w) => Some(w),
            Err(e) => return emit_stage_err_if_requested(&args, &e.to_string()),
        },
        _ => None,
    };
    let baseline = match (run_profile, args.baseline.as_ref()) {
        (RunProfile::Engineer, Some(p)) => match BaselineFilter::load(p) {
            Ok(b) => Some(b),
            Err(e) => return emit_stage_err_if_requested(&args, &e.to_string()),
        },
        _ => None,
    };
    req.formal = if args.formal {
        let mut fopts = req
            .config
            .as_ref()
            .map(|c| FormalRunOptions::from_policy(&c.policy))
            .unwrap_or_default();
        if args.enable_pulse {
            fopts.pulse = true;
        }
        fopts.keep_work_dir = args.keep_work.clone();
        Some(fopts)
    } else {
        None
    };

    req.dynamic = if args.dynamic {
        let mut dopts = req
            .config
            .as_ref()
            .map(|c| DynamicRunOptions::from_policy(&c.policy))
            .unwrap_or_default();
        if let Some(s) = args.sim {
            dopts.simulator = match s {
                CliSim::Auto => DynamicSimulator::Auto,
                CliSim::Iverilog => DynamicSimulator::Iverilog,
                CliSim::Verilator => DynamicSimulator::Verilator,
            };
        }
        if let Some(c) = args.cycles {
            if c > u32::MAX as usize {
                return emit_stage_err_if_requested(
                    &args,
                    &format!("`--cycles` must be <= {} (got {c})", u32::MAX),
                );
            }
            dopts.cycles = c.max(64);
        }
        if let Some(s) = args.seeds {
            dopts.seeds = s.clamp(1, 16);
        }
        if let Some(sb) = args.seed_base {
            dopts.seed_base = sb;
        }
        if args.enable_pulse {
            dopts.enable_pulse = true;
        }
        dopts.dynamic_all = args.dynamic_all;
        dopts.tb_cmd = args.tb_cmd.clone();
        dopts.keep_work_dir = args.keep_work.clone();
        Some(dopts)
    } else {
        None
    };

    req.strict = args.strict;
    req.defer_reconvergence = args.defer_reconvergence;
    req.min_sync_stages = args.min_sync_stages;
    req.raw_multibit_limit = args.raw_multibit_limit;
    req.sync_primitives = args.sync_primitives.clone();
    req.clock_trace_depth = args.clock_trace_depth;
    req.keep_json = args.keep_json.clone();
    let outcome = match run_lint(&req, waivers.as_ref(), baseline.as_ref()) {
        Ok(o) => o,
        Err(e) => return emit_stage_err_if_requested(&args, &e),
    };
    let LintOutcome {
        netlist: nl,
        setup: setup_res,
        plan,
        report,
        frontend_used,
        elab_ms,
        load_ms,
    } = outcome;

    if let Some(ref dm_path) = args.emit_domain_map {
        let export = setup_res.to_domain_map_export(&nl);
        if let Err(e) = fs::write(dm_path, serde_json::to_string_pretty(&export).unwrap()) {
            return emit_stage_err_if_requested(
                &args,
                &format!("failed to write domain map `{}`: {e}", dm_path.display()),
            );
        }
    }
    if let Some(ref plan_path) = args.emit_plan {
        if let Err(e) = fs::write(plan_path, serde_json::to_string_pretty(&plan).unwrap()) {
            return emit_stage_err_if_requested(
                &args,
                &format!("failed to write CdcPlan `{}`: {e}", plan_path.display()),
            );
        }
    }
    if let Some(ref dot_path) = args.emit_dot {
        let dot = format_dot(&setup_res.summary, &plan);
        if let Err(e) = fs::write(dot_path, dot) {
            return emit_stage_err_if_requested(
                &args,
                &format!("failed to write DOT graph `{}`: {e}", dot_path.display()),
            );
        }
    }
    if let Some(ref wt_path) = args.emit_waiver_template {
        let tmpl = generate_waiver_template(&report.findings);
        if let Err(e) = fs::write(wt_path, tmpl) {
            return emit_stage_err_if_requested(
                &args,
                &format!(
                    "failed to write waiver template `{}`: {e}",
                    wt_path.display()
                ),
            );
        }
    }

    let rendered = match args.format {
        LintFormat::Text => format_text(
            &report,
            &setup_res.summary,
            &plan,
            &frontend_used,
            elab_ms,
            load_ms,
        ),
        LintFormat::Json => serde_json::to_string_pretty(&report).unwrap(),
        LintFormat::Sarif => format_sarif(&report),
        LintFormat::Md => format_markdown(&report, &setup_res.summary, &plan),
    };

    if let Some(ref out_file) = args.output {
        if let Err(e) = fs::write(out_file, &rendered) {
            return emit_stage_err_if_requested(
                &args,
                &format!("failed to write report `{}`: {e}", out_file.display()),
            );
        }
    } else {
        print!("{rendered}");
        if !rendered.ends_with('\n') {
            println!();
        }
    }

    if let Some(ref sr_path) = args.emit_stage_report {
        if let Some(parent) = sr_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = fs::create_dir_all(parent);
        }
        let sr = format_stage_report(
            &report,
            &setup_res.summary,
            &plan,
            &args.stage_name,
            &args.stage_point_id,
            &args.stage_feature,
        );
        if let Err(e) = fs::write(sr_path, sr) {
            eprintln!(
                "error: failed to write stage report `{}`: {e}",
                sr_path.display()
            );
            return ExitCode::from(2);
        }
    }

    match report.verdict {
        Verdict::Pass => ExitCode::SUCCESS,
        Verdict::Fail | Verdict::Inconclusive | Verdict::Error => ExitCode::from(1),
    }
}

fn cmd_prove(args: ProveArgs) -> ExitCode {
    let filter_kind = match args.obligation {
        Some(ref s) => match ObligationKind::from_id(s) {
            Some(k) => Some(k),
            None => {
                eprintln!("error: unknown obligation kind `{s}`");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let run_profile = cli_profile(args.profile);
    let (req, nl, setup, plan, elab_ms, load_ms, frontend_used) =
        match load_structural_context(&args.input, run_profile) {
            Ok(ctx) => ctx,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };

    let mut fopts = req
        .config
        .as_ref()
        .map(|c| FormalRunOptions::from_policy(&c.policy))
        .unwrap_or_default();
    if args.enable_pulse || filter_kind == Some(ObligationKind::Pulse) {
        fopts.pulse = true;
    }
    if filter_kind == Some(ObligationKind::Gray) {
        fopts.gray = true;
    }
    if filter_kind == Some(ObligationKind::Stability) {
        fopts.stability = true;
    }
    if let Some(s) = args.solver {
        fopts.solver = match s {
            CliSolver::Bitwuzla => FormalSolver::Bitwuzla,
            CliSolver::Z3 => FormalSolver::Z3,
        };
    }
    if let Some(d) = args.bmc_depth {
        if !(MIN_BMC_DEPTH..=MAX_BMC_DEPTH).contains(&d) {
            eprintln!(
                "error: `--bmc-depth` must be between {MIN_BMC_DEPTH} and {MAX_BMC_DEPTH} (got {d})"
            );
            return ExitCode::from(2);
        }
        fopts.bmc_depth = d;
    }
    if let Some(t) = args.timeout {
        if !(MIN_TIMEOUT_SEC..=MAX_TIMEOUT_SEC).contains(&t) {
            eprintln!(
                "error: `--timeout` must be between {MIN_TIMEOUT_SEC} and {MAX_TIMEOUT_SEC} (got {t})"
            );
            return ExitCode::from(2);
        }
        fopts.timeout_sec = t;
        fopts.total_budget_sec = t.saturating_mul(8).max(180);
    }
    if let Some(j) = args.jobs {
        fopts.max_workers = j.clamp(1, 3);
    }
    if run_profile == RunProfile::Benchmark {
        fopts.require_benchmark_proofs = true;
    }
    fopts.filter_kind = filter_kind;
    fopts.keep_work_dir = args.keep_work.clone();

    let summary = run_formal(&nl, &setup, &plan, &fopts);
    println!("=== CDC Formal Proof Engine: {} ===", nl.top_module);
    println!(
        "Frontend : {} (elab {} ms, IR {} ms, structural {} ms, formal {} ms)",
        frontend_used, elab_ms, load_ms, plan.structural_ms, summary.elapsed_ms
    );
    println!(
        "Summary  : {} obligations ({} classes, {} reduced) | proven={} bounded={} cex={} timeout={} unknown={} tool_err={}",
        summary.obligations,
        summary.equiv_classes,
        summary.equiv_reduced,
        summary.proven,
        summary.bounded_pass,
        summary.counterexamples,
        summary.timeouts,
        summary.unknown,
        summary.tool_errors
    );
    for r in &summary.results {
        let vcd_note = r
            .vcd
            .as_deref()
            .map(|v| format!(" vcd={v}"))
            .unwrap_or_default();
        println!(
            "  [{:?}] {} ({} -> {}) {} [{} {}ms]{}",
            r.outcome,
            r.obligation_id,
            r.src_domain,
            r.dst_domain,
            r.sink,
            r.engine,
            r.elapsed_ms,
            vcd_note
        );
    }

    if let Some(ref out_p) = args.json {
        let payload = json!({
            "top_module": nl.top_module,
            "frontend": frontend_used,
            "formal": summary,
        });
        if let Err(e) = fs::write(out_p, serde_json::to_string_pretty(&payload).unwrap()) {
            eprintln!("error: failed to write `{}`: {e}", out_p.display());
            return ExitCode::from(2);
        }
    }

    if let Some(kind) = filter_kind {
        if summary.obligations == 0 {
            eprintln!(
                "error: no `{}` obligations were generated for `{}`",
                kind.id(),
                nl.top_module
            );
            return ExitCode::from(1);
        }
    }
    if summary.has_counterexample() || summary.has_inconclusive() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn cmd_qualify(args: QualifyArgs) -> ExitCode {
    if !(1..=MAX_TIMEOUT_SEC).contains(&args.timeout) {
        eprintln!(
            "error: `--timeout` must be between 1 and {MAX_TIMEOUT_SEC} (got {})",
            args.timeout
        );
        return ExitCode::from(2);
    }
    let cases = match discover_cases(&args.corpus) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let opts = RunnerOptions {
        jobs: args.jobs,
        filter: args.filter.clone(),
        timeout_sec: args.timeout,
        formal_only: args.formal,
        dynamic_only: args.dynamic,
    };
    let (outcomes, wall) = match run_corpus(&cases, &opts) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let summary = summarize(&outcomes, wall);
    print!("{}", format_report(&summary, &outcomes, args.verbose));
    if let Some(ref p) = args.json {
        let payload = json!({ "summary": summary, "cases": outcomes });
        if let Err(e) = fs::write(p, serde_json::to_string_pretty(&payload).unwrap()) {
            eprintln!("error: failed to write `{}`: {e}", p.display());
            return ExitCode::from(2);
        }
    }
    if let Some(ref p) = args.report {
        let md = format_markdown_report(&summary, &outcomes, args.min_external_precision);
        if let Err(e) = fs::write(p, md) {
            eprintln!("error: failed to write `{}`: {e}", p.display());
            return ExitCode::from(2);
        }
    }
    let gates = summary.gate_failures(args.min_external_precision);
    if gates.is_empty() {
        println!("GATES  : all green");
        ExitCode::SUCCESS
    } else {
        for g in &gates {
            println!("GATE FAILED: {g}");
        }
        ExitCode::from(1)
    }
}

fn cmd_inject(args: InjectArgs) -> ExitCode {
    let (req, nl, setup, plan, _, _, _) =
        match load_structural_context(&args.input, RunProfile::Engineer) {
            Ok(ctx) => ctx,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
    let iopts = InjectOptions {
        enable_jitter: !args.no_jitter
            && req
                .config
                .as_ref()
                .is_none_or(|c| c.policy.enable_meta_injection),
        enable_x_injection: !args.no_x_inject,
        embed_monitors: !args.no_embed_monitors,
        enable_pulse: args.enable_pulse,
        out_verilog: args.output,
        emit_monitors: args.emit_monitors,
        timeout_sec: 120,
    };
    match run_inject(&nl, &setup, &plan, &iopts) {
        Ok(rep) => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
            } else {
                println!(
                    "Injected `{}` -> {} (jitter={}, x_windows={}, monitors={}, {} ms)",
                    rep.top_module,
                    rep.out_verilog.display(),
                    rep.jitter_chains,
                    rep.x_windows,
                    rep.monitors,
                    rep.elapsed_ms
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    cdc_verifier::eda::runner::enforce_cpu_cap(3);
    let cli = Cli::parse();
    match cli.cmd {
        Commands::Doctor => cmd_doctor(),
        Commands::ValidateConfig { config } => cmd_validate_config(config),
        Commands::Setup(args) => cmd_setup(*args),
        Commands::Lint(args) => cmd_lint(*args, false),
        Commands::Analyze(args) => cmd_lint(*args, true),
        Commands::Prove(args) => cmd_prove(*args),
        Commands::Inject(args) => cmd_inject(*args),
        Commands::Verify(mut args) => {
            args.formal = true;
            args.dynamic = true;
            cmd_lint(*args, false)
        }
        Commands::Qualify(args) => cmd_qualify(args),
    }
}
