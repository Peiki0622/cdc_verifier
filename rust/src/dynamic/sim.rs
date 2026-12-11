//! Multi-clock simulation runner (`iverilog`/`vvp`, `Verilator`, and external `--tb-cmd`).

use super::instrument::{instrument_netlist, InstrumentStats};
use super::monitor::MonitorMeta;
use super::{DynamicOutcome, DynamicRunOptions, DynamicSummary, DynamicViolation};
use crate::config::DynamicSimulator;
use crate::eda::runner::{allocate_witness_dir, run_command, vcd_has_timestamps};
use crate::eda::toolchain::resolve_binary;
use crate::formal::harness::{build_harness_ports, sv_ident, HarnessPort, PortRole};
use crate::formal::{FormalObligation, ObligationSpec};
use crate::ir::netlist::Netlist;
use crate::model::{CdcPlan, ClockEdge};
use crate::setup::census::SetupResult;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TB_TOP: &str = "cdc_dyn_tb";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSim {
    Iverilog,
    Verilator,
}

impl ResolvedSim {
    fn label(self) -> &'static str {
        match self {
            ResolvedSim::Iverilog => "iverilog",
            ResolvedSim::Verilator => "verilator",
        }
    }
}

pub fn execute_simulation(
    nl: &Netlist,
    setup: &SetupResult,
    plan: &CdcPlan,
    obligations: &[FormalObligation],
    opts: &DynamicRunOptions,
    t0: Instant,
) -> DynamicSummary {
    let mut tmp_guard: Option<tempfile::TempDir> = None;
    let raw_work_dir = match opts.keep_work_dir {
        Some(ref dir) => dir.clone(),
        None => match tempfile::Builder::new().prefix("cdc-verify-dyn-").tempdir() {
            Ok(t) => tmp_guard.insert(t).path().to_path_buf(),
            Err(e) => return tool_err("none", opts.cycles, format!("tempdir error: {e}"), t0),
        },
    };
    if let Err(e) = fs::create_dir_all(&raw_work_dir) {
        return tool_err("none", opts.cycles, format!("mkdir error: {e}"), t0);
    }
    let work_dir = match fs::canonicalize(&raw_work_dir) {
        Ok(p) => p,
        Err(e) => {
            return tool_err(
                "none",
                opts.cycles,
                format!("canonicalize work_dir error: {e}"),
                t0,
            )
        }
    };

    let explicit_vcd_dir = opts.keep_work_dir.as_ref().map(|_| work_dir.clone());

    if let Some(ref cmd_str) = opts.tb_cmd {
        let inst_sv = work_dir.join("dut_cdc_inst.sv");
        let stats = match instrument_netlist(
            nl,
            setup,
            plan,
            obligations,
            opts.enable_jitter,
            opts.enable_x_injection,
            &inst_sv,
            None,
            opts.timeout_sec,
        ) {
            Ok(s) => s,
            Err(e) => return tool_err("yosys", opts.cycles, e, t0),
        };
        return run_external_tb(
            &nl.top_module,
            cmd_str,
            &inst_sv,
            &work_dir,
            explicit_vcd_dir.as_deref(),
            &stats,
            opts,
            t0,
        );
    }

    if opts.cycles > u32::MAX as usize {
        return tool_err(
            "none",
            opts.cycles,
            format!(
                "dynamic cycles `{}` exceeds 32-bit testbench counter maximum ({})",
                opts.cycles,
                u32::MAX
            ),
            t0,
        );
    }
    let actual_cycles = opts.cycles.max(64);
    let actual_cycles_u32 = actual_cycles as u32;
    let Some(sim) = pick_simulator(opts.simulator, opts.enable_x_injection, nl.cells.len()) else {
        return tool_err(
            "none",
            actual_cycles,
            "neither `iverilog`/`vvp` nor `verilator` found in PATH".into(),
            t0,
        );
    };

    let inst_sv = work_dir.join("dut_cdc_inst.sv");
    let use_x = opts.enable_x_injection && sim == ResolvedSim::Iverilog;
    let stats = match instrument_netlist(
        nl,
        setup,
        plan,
        obligations,
        opts.enable_jitter,
        use_x,
        &inst_sv,
        None,
        opts.timeout_sec,
    ) {
        Ok(s) => s,
        Err(e) => return tool_err("yosys", actual_cycles, e, t0),
    };

    let mut summary = DynamicSummary::new(sim.label(), actual_cycles, &stats);
    let tb_sv = work_dir.join("cdc_dyn_tb.sv");
    let tb_code = render_auto_tb(nl, setup, obligations, actual_cycles_u32);
    if let Err(e) = fs::write(&tb_sv, tb_code) {
        return summary.finish(
            DynamicOutcome::ToolError,
            format!("write TB failed: {e}"),
            t0,
        );
    }

    let runner_bin = match compile_auto_tb(sim, &inst_sv, &tb_sv, &work_dir, opts.timeout_sec) {
        Ok(b) => b,
        Err((timed_out, msg)) => {
            let outcome = if timed_out {
                DynamicOutcome::Timeout
            } else {
                DynamicOutcome::ToolError
            };
            return summary.finish(outcome, tail_lines(&msg, 12), t0);
        }
    };

    let mut seen_keys: HashSet<(String, String, String)> = HashSet::new();

    for s_idx in 0..opts.seeds.max(1) {
        let seed = opts.seed_base.wrapping_add(s_idx as u32);
        let (out, timed_out, exit_code) =
            match exec_sim_seed(sim, &runner_bin, &work_dir, seed, false, opts.timeout_sec) {
                Ok(v) => v,
                Err(e) => return summary.finish(DynamicOutcome::ToolError, e, t0),
            };
        summary.seeds_run += 1;
        if timed_out {
            return summary.finish(
                DynamicOutcome::Timeout,
                format!("simulation timed out on seed {seed}"),
                t0,
            );
        }
        summary.log_tail = tail_lines(&out, 10);
        if exit_code != 0 || !has_done_banner(&out, seed) || has_proto_truncation(&out) {
            let msg = format!(
                "simulator terminated abnormally or overflowed protocol stream (rc={exit_code}) on seed {seed}: {}",
                summary.log_tail
            );
            return summary.finish(DynamicOutcome::ToolError, msg, t0);
        }
        let (seed_viols, seed_hits, seed_cov) =
            match parse_sim_output(&out, seed, &stats.monitors_by_id) {
                Ok(parsed) => parsed,
                Err(parse_err) => {
                    return summary.finish(
                        DynamicOutcome::ToolError,
                        format!("on seed {seed}: {parse_err}"),
                        t0,
                    );
                }
            };
        summary.activity_hits = summary.activity_hits.saturating_add(seed_hits);
        summary.covered_obligations.extend(seed_cov);

        if !seed_viols.is_empty() {
            let (matched_viols, saved_vcd) = match replay_vcd_witness(
                sim,
                &runner_bin,
                &work_dir,
                explicit_vcd_dir.as_deref(),
                &nl.top_module,
                seed,
                opts.timeout_sec,
                &seed_viols,
                &stats.monitors_by_id,
            ) {
                Ok(v) => v,
                Err((outcome, msg)) => return summary.finish(outcome, msg, t0),
            };
            for mut v in matched_viols {
                v.vcd = Some(saved_vcd.clone());
                if seen_keys.insert((v.monitor_id.clone(), v.rule_code.clone(), v.sink.clone())) {
                    summary.violations.push(v);
                }
            }
            break;
        }
    }

    let outcome = if summary.violations.is_empty() {
        DynamicOutcome::Pass
    } else {
        DynamicOutcome::Fail
    };
    let tail = std::mem::take(&mut summary.log_tail);
    summary.finish(outcome, tail, t0)
}

#[allow(clippy::too_many_arguments)]
fn replay_vcd_witness(
    sim: ResolvedSim,
    runner_bin: &Path,
    work_dir: &Path,
    explicit_vcd_dir: Option<&Path>,
    top_module: &str,
    seed: u32,
    timeout_sec: u64,
    seed_viols: &[DynamicViolation],
    monitors_by_id: &HashMap<String, MonitorMeta>,
) -> Result<(Vec<DynamicViolation>, String), (DynamicOutcome, String)> {
    let trace_vcd = work_dir.join("cdc_trace.vcd");
    clear_stale_file(&trace_vcd).map_err(|msg| (DynamicOutcome::ToolError, msg))?;
    let (rep_out, rep_to, rep_rc) =
        exec_sim_seed(sim, runner_bin, work_dir, seed, true, timeout_sec)
            .map_err(|e| (DynamicOutcome::ToolError, e))?;
    if rep_to {
        return Err((
            DynamicOutcome::Timeout,
            format!("VCD replay timed out on seed {seed}"),
        ));
    }
    if rep_rc != 0 || !has_done_banner(&rep_out, seed) || has_proto_truncation(&rep_out) {
        return Err((
            DynamicOutcome::ToolError,
            format!("VCD replay terminated abnormally (rc={rep_rc}) on seed {seed}"),
        ));
    }
    let (rep_viols, _, _) = parse_sim_output(&rep_out, seed, monitors_by_id).map_err(|e| {
        (
            DynamicOutcome::ToolError,
            format!("during VCD replay on seed {seed}: {e}"),
        )
    })?;
    let matched = match_replayed_violations(seed_viols, rep_viols).ok_or_else(|| {
        (
            DynamicOutcome::ToolError,
            format!(
                "violation on seed {seed} did not reproduce at matching sim_time during VCD replay"
            ),
        )
    })?;
    let vcd_save_dir = resolve_vcd_save_dir(explicit_vcd_dir)
        .map_err(|e| (DynamicOutcome::ToolError, format!("witness dir error: {e}")))?;
    let saved_vcd = persist_vcd(&trace_vcd, &vcd_save_dir, top_module, seed).ok_or_else(|| {
        (
            DynamicOutcome::ToolError,
            format!("failed to persist valid VCD witness on seed {seed}"),
        )
    })?;
    Ok((matched, saved_vcd))
}

#[allow(clippy::too_many_arguments)]
fn run_external_tb(
    top_module: &str,
    cmd_str: &str,
    inst_sv: &Path,
    work_dir: &Path,
    explicit_vcd_dir: Option<&Path>,
    stats: &InstrumentStats,
    opts: &DynamicRunOptions,
    t0: Instant,
) -> DynamicSummary {
    let mut summary = DynamicSummary::new("external-tb", opts.cycles, stats);

    for s_idx in 0..opts.seeds.max(1) {
        let seed = opts.seed_base.wrapping_add(s_idx as u32);
        let vcd_cand = work_dir.join(format!("tb_seed_{seed}.vcd"));
        if let Err(msg) = clear_stale_file(&vcd_cand) {
            return summary.finish(DynamicOutcome::ToolError, msg, t0);
        }
        let args = vec![
            format!("CDC_INSTRUMENTED_SV={}", inst_sv.display()),
            format!("CDC_META_SEED={seed}"),
            format!("CDC_VCD_OUT={}", vcd_cand.display()),
            "bash".into(),
            "-lc".into(),
            cmd_str.to_string(),
        ];
        let res = match run_command(
            "env",
            &args,
            None,
            Duration::from_secs(opts.timeout_sec.max(5)),
        ) {
            Ok(r) => r,
            Err(e) => return summary.finish(DynamicOutcome::ToolError, e.to_string(), t0),
        };
        summary.seeds_run += 1;
        if res.timed_out {
            return summary.finish(
                DynamicOutcome::Timeout,
                format!("external TB timed out on seed {seed}"),
                t0,
            );
        }
        let combined = format!("{}\n{}", res.stdout, res.stderr);
        summary.log_tail = tail_lines(&combined, 12);
        if has_proto_truncation(&combined) {
            return summary.finish(
                DynamicOutcome::ToolError,
                format!("external TB overflowed protocol stream on seed {seed}"),
                t0,
            );
        }
        let (seed_viols, hits, seed_cov) =
            match parse_sim_output(&combined, seed, &stats.monitors_by_id) {
                Ok(parsed) => parsed,
                Err(parse_err) => {
                    return summary.finish(
                        DynamicOutcome::ToolError,
                        format!("external TB output error on seed {seed}: {parse_err}"),
                        t0,
                    );
                }
            };
        summary.activity_hits = summary.activity_hits.saturating_add(hits);
        summary.covered_obligations.extend(seed_cov);

        if seed_viols.is_empty() && res.exit_code != 0 {
            let msg = format!(
                "external TB exited with rc={} without CDC monitor findings on seed {seed}: {}",
                res.exit_code, summary.log_tail
            );
            return summary.finish(DynamicOutcome::ToolError, msg, t0);
        }
        if seed_viols.is_empty() && !has_dut_done_banner(&combined, seed) {
            let msg = format!(
                "external TB exited without instrumented DUT completion record (`@@CDC_DUT_DONE|seed={seed}`) on seed {seed}: {}",
                summary.log_tail
            );
            return summary.finish(DynamicOutcome::ToolError, msg, t0);
        }
        if !seed_viols.is_empty() {
            let vcd_save_dir = match resolve_vcd_save_dir(explicit_vcd_dir) {
                Ok(dir) => dir,
                Err(e) => {
                    return summary.finish(
                        DynamicOutcome::ToolError,
                        format!("witness dir error: {e}"),
                        t0,
                    );
                }
            };
            let Some(witness_path) = persist_vcd(&vcd_cand, &vcd_save_dir, top_module, seed) else {
                return summary.finish(
                    DynamicOutcome::ToolError,
                    format!(
                        "external TB failed on seed {seed} without writing a valid VCD to $CDC_VCD_OUT"
                    ),
                    t0,
                );
            };
            for mut v in seed_viols {
                if v.vcd.is_none() {
                    v.vcd = Some(witness_path.clone());
                }
                summary.violations.push(v);
            }
            break;
        }
    }

    let outcome = if summary.violations.is_empty() {
        DynamicOutcome::Pass
    } else {
        DynamicOutcome::Fail
    };
    let tail = std::mem::take(&mut summary.log_tail);
    summary.finish(outcome, tail, t0)
}

fn pick_simulator(
    pref: DynamicSimulator,
    enable_x: bool,
    cell_count: usize,
) -> Option<ResolvedSim> {
    let has_iv = resolve_binary("iverilog").is_some() && resolve_binary("vvp").is_some();
    let has_vl = resolve_binary("verilator").is_some();
    match pref {
        DynamicSimulator::Iverilog => has_iv.then_some(ResolvedSim::Iverilog),
        DynamicSimulator::Verilator => has_vl.then_some(ResolvedSim::Verilator),
        DynamicSimulator::Auto => {
            if enable_x && cell_count <= 1500 && has_iv {
                Some(ResolvedSim::Iverilog)
            } else if has_vl {
                Some(ResolvedSim::Verilator)
            } else if has_iv {
                Some(ResolvedSim::Iverilog)
            } else {
                None
            }
        }
    }
}

fn compile_auto_tb(
    sim: ResolvedSim,
    inst_sv: &Path,
    tb_sv: &Path,
    work_dir: &Path,
    timeout_sec: u64,
) -> Result<PathBuf, (bool, String)> {
    let rel_arg =
        |p: &Path| -> String { p.strip_prefix(work_dir).unwrap_or(p).display().to_string() };
    match sim {
        ResolvedSim::Iverilog => {
            let iv = resolve_binary("iverilog").ok_or((false, "iverilog not found".into()))?;
            let out_vvp = work_dir.join("sim.vvp");
            let args = vec![
                "-g2012".into(),
                "-s".into(),
                TB_TOP.into(),
                "-o".into(),
                rel_arg(&out_vvp),
                rel_arg(inst_sv),
                rel_arg(tb_sv),
            ];
            let res = run_command(
                &iv.display().to_string(),
                &args,
                Some(work_dir),
                Duration::from_secs(timeout_sec.max(10)),
            )
            .map_err(|e| (false, e.to_string()))?;
            if res.timed_out || res.exit_code != 0 {
                return Err((res.timed_out, format!("{}\n{}", res.stdout, res.stderr)));
            }
            Ok(out_vvp)
        }
        ResolvedSim::Verilator => {
            let vl = resolve_binary("verilator").ok_or((false, "verilator not found".into()))?;
            let mdir = work_dir.join("obj_dir");
            let bin_name = "Vcdc_dyn_tb";
            let args = vec![
                "--binary".into(),
                "--timing".into(),
                "--trace".into(),
                "-j".into(),
                "2".into(),
                "-Wno-fatal".into(),
                "--top-module".into(),
                TB_TOP.into(),
                "-o".into(),
                bin_name.into(),
                "--Mdir".into(),
                rel_arg(&mdir),
                rel_arg(inst_sv),
                rel_arg(tb_sv),
            ];
            let bin_dir = vl
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let cur_path = std::env::var("PATH").unwrap_or_default();
            let env_args = vec![
                format!("PATH={bin_dir}:{cur_path}"),
                vl.display().to_string(),
            ]
            .into_iter()
            .chain(args)
            .collect::<Vec<_>>();
            let res = run_command(
                "env",
                &env_args,
                Some(work_dir),
                Duration::from_secs(timeout_sec.max(30)),
            )
            .map_err(|e| (false, e.to_string()))?;
            if res.timed_out || res.exit_code != 0 {
                return Err((res.timed_out, format!("{}\n{}", res.stdout, res.stderr)));
            }
            Ok(mdir.join(bin_name))
        }
    }
}

fn exec_sim_seed(
    sim: ResolvedSim,
    compiled_path: &Path,
    work_dir: &Path,
    seed: u32,
    dump_vcd: bool,
    timeout_sec: u64,
) -> Result<(String, bool, i32), String> {
    let mut plusargs = vec![format!("+cdc_meta_seed={seed}")];
    if dump_vcd {
        plusargs.push("+cdc_vcd".into());
    }
    let (prog, args) = match sim {
        ResolvedSim::Iverilog => {
            let vvp = resolve_binary("vvp").ok_or_else(|| "vvp not found".to_string())?;
            let mut a = vec![compiled_path.display().to_string()];
            a.extend(plusargs);
            (vvp.display().to_string(), a)
        }
        ResolvedSim::Verilator => (compiled_path.display().to_string(), plusargs),
    };
    let res = run_command(
        &prog,
        &args,
        Some(work_dir),
        Duration::from_secs(timeout_sec.max(5)),
    )
    .map_err(|e| e.to_string())?;
    Ok((
        format!("{}\n{}", res.stdout, res.stderr),
        res.timed_out,
        res.exit_code,
    ))
}

fn resolve_vcd_save_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    match explicit {
        Some(dir) => Ok(dir.to_path_buf()),
        None => allocate_witness_dir("dyn"),
    }
}

fn violation_key(v: &DynamicViolation) -> (&str, &str, &str, u32, u64) {
    (
        v.monitor_id.as_str(),
        v.rule_code.as_str(),
        v.sink.as_str(),
        v.seed,
        v.sim_time,
    )
}

fn match_replayed_violations(
    seed_viols: &[DynamicViolation],
    rep_viols: Vec<DynamicViolation>,
) -> Option<Vec<DynamicViolation>> {
    let seed_keys: HashSet<_> = seed_viols.iter().map(violation_key).collect();
    let rep_keys: HashSet<_> = rep_viols.iter().map(violation_key).collect();
    (seed_keys == rep_keys).then_some(rep_viols)
}

fn has_done_banner(text: &str, seed: u32) -> bool {
    let expected = format!("@@CDC_SIM_DONE|seed={seed}");
    text.lines().any(|l| l.trim() == expected)
}

fn has_dut_done_banner(text: &str, seed: u32) -> bool {
    let expected = format!("@@CDC_DUT_DONE|seed={seed}");
    text.lines().any(|l| l.trim() == expected)
}

fn has_proto_truncation(text: &str) -> bool {
    text.lines()
        .any(|l| l.trim().starts_with("@@CDC_TRUNCATED|"))
}

fn clear_stale_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "failed to remove stale file `{}`: {e}",
            path.display()
        )),
    }
}

fn parse_sim_output(
    text: &str,
    requested_seed: u32,
    monitors: &HashMap<String, MonitorMeta>,
) -> Result<(Vec<DynamicViolation>, usize, BTreeSet<String>), String> {
    let mut viols = Vec::new();
    let mut hits = 0usize;
    let mut covered = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("@@CDC_VIOLATION|") {
            let parts: Vec<&str> = rest.split('|').collect();
            let is_compact = parts.len() >= 2
                && !parts[0].trim().is_empty()
                && parts[1..]
                    .iter()
                    .all(|kv| kv.starts_with("seed=") || kv.starts_with("time="));
            let kv_slice = if is_compact {
                &parts[1..]
            } else {
                if parts.len() < 5
                    || parts[0].trim().is_empty()
                    || parts[1].trim().is_empty()
                    || parts[4].trim().is_empty()
                {
                    return Err(format!("malformed CDC violation record `{trimmed}`"));
                }
                &parts[5..]
            };
            let mut seed = requested_seed;
            let mut sim_time: Option<u64> = None;
            for kv in kv_slice {
                if let Some(v) = kv.strip_prefix("seed=") {
                    let parsed: u32 = v.trim().parse().map_err(|_| {
                        format!("malformed seed in CDC violation record `{trimmed}`")
                    })?;
                    if parsed != requested_seed {
                        return Err(format!(
                            "seed mismatch in CDC violation record `{trimmed}` (reported {parsed}, expected {requested_seed})"
                        ));
                    }
                    seed = parsed;
                } else if let Some(v) = kv.strip_prefix("time=") {
                    sim_time = Some(v.trim().parse().map_err(|_| {
                        format!("malformed time in CDC violation record `{trimmed}`")
                    })?);
                } else {
                    return Err(format!("malformed CDC violation record `{trimmed}`"));
                }
            }
            let Some(sim_time) = sim_time else {
                return Err(format!(
                    "missing `time=` field in CDC violation record `{trimmed}`"
                ));
            };
            let mon_id = if is_compact {
                parts[0].trim()
            } else {
                parts[1].trim()
            };
            let Some(meta) = monitors.get(mon_id) else {
                return Err(format!(
                    "unknown CDC monitor `{mon_id}` in violation record `{trimmed}`"
                ));
            };
            if !is_compact
                && (parts[0].trim() != meta.rule_code
                    || parts[2].trim() != meta.src_domain
                    || parts[3].trim() != meta.dst_domain
                    || parts[4].trim() != meta.sink)
            {
                return Err(format!(
                    "conflicting metadata for CDC monitor `{mon_id}` in violation record `{trimmed}`"
                ));
            }
            viols.push(DynamicViolation {
                rule_code: meta.rule_code.clone(),
                monitor_id: mon_id.to_string(),
                src_domain: meta.src_domain.clone(),
                dst_domain: meta.dst_domain.clone(),
                sink: meta.sink.clone(),
                seed,
                sim_time,
                vcd: None,
                src_loc: meta.src_loc.clone(),
            });
        } else if let Some(rest) = trimmed.strip_prefix("@@CDC_ACT|") {
            let Some((obl_id, cnt_str)) = rest.rsplit_once('|') else {
                return Err(format!("malformed CDC activity record `{trimmed}`"));
            };
            let obl_key = obl_id.trim();
            if obl_key.is_empty() {
                return Err(format!("malformed CDC activity record `{trimmed}`"));
            }
            let cnt = cnt_str
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("malformed count in CDC activity record `{trimmed}`"))?;
            if cnt > 0 && monitors.contains_key(obl_key) {
                hits = hits.saturating_add(cnt);
                covered.insert(obl_key.to_string());
            }
        }
    }
    Ok((viols, hits, covered))
}

fn persist_vcd(src: &Path, dst_dir: &Path, top: &str, seed: u32) -> Option<String> {
    if !vcd_has_timestamps(src) {
        return None;
    }
    fs::create_dir_all(dst_dir).ok()?;
    let clean_top: String = top
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dst = dst_dir.join(format!("{clean_top}__dyn_seed{seed}.vcd"));
    if src == dst {
        return Some(dst.display().to_string());
    }
    fs::copy(src, &dst).ok()?;
    Some(dst.display().to_string())
}

/// Auto-generate a self-contained SystemVerilog multi-clock stimulus testbench (`cdc_dyn_tb`).
fn render_auto_tb(
    nl: &Netlist,
    setup: &SetupResult,
    obligations: &[FormalObligation],
    cycles: u32,
) -> String {
    let ports: Vec<HarnessPort> = build_harness_ports(nl, setup);
    let pulse_pins: HashSet<(String, usize)> = obligations
        .iter()
        .filter_map(|o| match &o.spec {
            ObligationSpec::Pulse {
                src_input_port,
                src_input_bit,
                ..
            } => Some((src_input_port.clone(), *src_input_bit)),
            _ => None,
        })
        .collect();

    let coprimes = [11u64, 13, 17, 19, 23, 29, 31, 37];
    let mut raw_lanes: Vec<(String, usize, Option<f64>, ClockEdge)> = Vec::new();
    for p in &ports {
        if let PortRole::Clock {
            ref bit_const,
            ref bit_edge,
            ..
        } = p.role
        {
            let pidx = nl.port_by_name.get(&p.name).copied();
            for b in 0..p.width.max(1) {
                if bit_const.get(b).copied().flatten().is_some() {
                    continue;
                }
                let bit_opt = pidx.and_then(|pi| nl.ports[pi].bits.get(b)).copied();
                if bit_opt.is_some_and(|bid| {
                    bid.is_const() || setup.domain_map.case_analysis.contains_key(&bid)
                }) {
                    continue;
                }
                let sdc_per = bit_opt
                    .and_then(|bid| setup.domain_map.bit_to_clock_domains.get(&bid))
                    .and_then(|ds| ds.first())
                    .and_then(|d| setup.domain_map.domains[d.0 as usize].period_ns)
                    .filter(|&v| v.is_finite() && v > 0.0);
                let edge = bit_edge.get(b).copied().unwrap_or(ClockEdge::Posedge);
                raw_lanes.push((p.name.clone(), b, sdc_per, edge));
            }
        }
    }
    // Scale all declared periods by one shared factor so even sub-nanosecond clocks have >= 50 ps
    // half-periods before adding a 0..=2 ps lane offset for asynchronous phase drift.
    let min_per = raw_lanes
        .iter()
        .filter_map(|(_, _, per, _)| *per)
        .fold(f64::INFINITY, f64::min);
    let ticks_per_ns = if min_per.is_finite() {
        (50.0 / min_per).max(10.0)
    } else {
        10.0
    };
    let mut clk_lanes: Vec<(Option<String>, usize, u64, ClockEdge)> =
        Vec::with_capacity(raw_lanes.len());
    let mut max_half = 16u64;
    for (idx, (pname, b, sdc_per, edge)) in raw_lanes.into_iter().enumerate() {
        let half = match sdc_per {
            Some(per) => {
                (per * ticks_per_ns).round().clamp(10.0, 1_000_000_000.0) as u64 + (idx as u64 % 3)
            }
            None => coprimes[idx % coprimes.len()],
        };
        max_half = max_half.max(half);
        clk_lanes.push((Some(pname), b, half, edge));
    }

    let mut s = String::from("`timescale 1ps/1ps\n");
    let _ = writeln!(s, "module {TB_TOP};");
    let _ = writeln!(s, "  int unsigned tb_seed = 32'd1;");
    let _ = writeln!(s, "  logic rst_released = 1'b0;");

    let port_aliases: Vec<String> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| tb_port_ident(i, &p.name))
        .collect();
    let alias_by_name: HashMap<&str, (&str, usize)> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.as_str(), (port_aliases[i].as_str(), p.width)))
        .collect();

    for (idx, p) in ports.iter().enumerate() {
        let rng = if p.width > 1 {
            format!("[{}:0] ", p.width - 1)
        } else {
            String::new()
        };
        let kw = if p.is_input { "logic" } else { "wire" };
        let init = match (&p.role, p.is_input) {
            (
                PortRole::Reset {
                    bit_active_low,
                    bit_const,
                    ..
                },
                true,
            ) => {
                let w = p.width.max(1);
                let lit: String = (0..w)
                    .rev()
                    .map(|b| match bit_const.get(b).copied().flatten() {
                        Some(val) => {
                            if val {
                                '1'
                            } else {
                                '0'
                            }
                        }
                        None => {
                            if bit_active_low.get(b).copied().unwrap_or(true) {
                                '0'
                            } else {
                                '1'
                            }
                        }
                    })
                    .collect();
                format!(" = {w}'b{lit}")
            }
            (PortRole::Clock { bit_const, .. }, true)
            | (PortRole::Data { bit_const, .. }, true) => {
                let lit: String = (0..p.width.max(1))
                    .rev()
                    .map(|b| {
                        if bit_const.get(b).copied().flatten() == Some(true) {
                            '1'
                        } else {
                            '0'
                        }
                    })
                    .collect();
                format!(" = {}'b{lit}", p.width.max(1))
            }
            _ => String::new(),
        };
        let _ = writeln!(s, "  {kw} {rng}{}{init};", port_aliases[idx]);
    }

    let conns: Vec<String> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| format!(".{}({})", sv_ident(&p.name), port_aliases[i]))
        .collect();
    let _ = writeln!(
        s,
        "  {} u_dut ({});",
        sv_ident(&nl.top_module),
        conns.join(", ")
    );

    if clk_lanes.is_empty() {
        let _ = writeln!(
            s,
            "  logic __tb_clk = 1'b0;\n  always #10 __tb_clk = ~__tb_clk;"
        );
        clk_lanes.push((None, 0, 10, ClockEdge::Posedge));
    } else {
        for (pname, b, half, _) in &clk_lanes {
            if let Some(pname) = pname {
                let lhs = port_bit_expr(&alias_by_name, pname, *b);
                let _ = writeln!(s, "  always #{half} {lhs} = ~{lhs};");
            }
        }
    }

    let clk_half: HashMap<(String, usize), u64> = clk_lanes
        .iter()
        .filter_map(|(n, b, h, _)| n.as_ref().map(|n| ((n.clone(), *b), *h)))
        .collect();
    let mut stim_lanes: Vec<(Option<String>, usize, u64, ClockEdge)> = clk_lanes;
    let mut stim_index: HashMap<(String, usize, ClockEdge), usize> = stim_lanes
        .iter()
        .enumerate()
        .filter_map(|(i, (n, b, _, e))| n.as_ref().map(|n| ((n.clone(), *b, *e), i)))
        .collect();
    let mut lane_targets: Vec<Vec<(String, usize, usize, bool)>> =
        vec![Vec::new(); stim_lanes.len()];
    for (idx, p) in ports.iter().enumerate() {
        let PortRole::Data {
            ref bit_clocks,
            ref bit_const,
            ref bit_quasi_static,
        } = p.role
        else {
            continue;
        };
        if !p.is_input {
            continue;
        }
        for b in 0..p.width.max(1) {
            if bit_const.get(b).copied().flatten().is_some()
                || bit_quasi_static.get(b).copied().unwrap_or(false)
            {
                continue;
            }
            let cidx = match bit_clocks.get(b).and_then(|c| c.as_ref()) {
                Some((cp, cb, edge)) => {
                    let key = (cp.clone(), *cb, *edge);
                    if let Some(&existing) = stim_index.get(&key) {
                        existing
                    } else if let Some(&half) = clk_half.get(&(cp.clone(), *cb)) {
                        let new_idx = stim_lanes.len();
                        stim_lanes.push((Some(cp.clone()), *cb, half, *edge));
                        lane_targets.push(Vec::new());
                        stim_index.insert(key, new_idx);
                        new_idx
                    } else {
                        0
                    }
                }
                None => 0,
            };
            let is_pulse = pulse_pins.contains(&(p.name.clone(), b));
            lane_targets[cidx].push((port_aliases[idx].clone(), p.width, b, is_pulse));
        }
    }

    let lane_is_active = |idx: usize, pname: Option<&str>, b: usize| -> bool {
        let Some(pname) = pname else {
            return true;
        };
        let Some(&pi) = nl.port_by_name.get(pname) else {
            return true;
        };
        let Some(&bid) = nl.ports[pi].bits.get(b) else {
            return false;
        };
        if bid.is_const() || setup.domain_map.case_analysis.contains_key(&bid) {
            return false;
        };
        nl.cells.is_empty() || !nl.sinks_of(bid).is_empty() || !lane_targets[idx].is_empty()
    };
    let mut active_lanes: Vec<usize> = stim_lanes
        .iter()
        .enumerate()
        .filter_map(|(i, (n, b, _, _))| lane_is_active(i, n.as_deref(), *b).then_some(i))
        .collect();
    if active_lanes.is_empty() {
        active_lanes.extend(0..stim_lanes.len());
    }
    let finish_lane = active_lanes
        .iter()
        .copied()
        .max_by_key(|&i| stim_lanes[i].2)
        .unwrap_or(0);
    let done_cond = active_lanes
        .iter()
        .map(|i| format!("done_{i}"))
        .collect::<Vec<_>>()
        .join(" && ");
    let last_cyc = cycles.saturating_sub(1);

    let q1 = (cycles / 4).max(1);
    let q2 = (cycles / 2).max(2);
    let q3 = (((cycles as u64) * 3) / 4).max(3) as u32;
    for k in 0..lane_targets.len() {
        let _ = writeln!(s, "  logic done_{k} = 1'b0;");
    }
    for (k, targets) in lane_targets.iter().enumerate() {
        let (ref cname, cb, _, edge) = stim_lanes[k];
        let clk_sig = match cname.as_deref() {
            Some(pname) => port_bit_expr(&alias_by_name, pname, cb),
            None => "__tb_clk".to_string(),
        };
        let edge_kw = match edge {
            ClockEdge::Posedge => "posedge",
            ClockEdge::Negedge => "negedge",
        };
        let init_salt = 0x9e37_79b9u32.wrapping_mul((k as u32) + 1) | 1;
        let _ = writeln!(s, "  logic [31:0] lfsr_{k} = 32'h{init_salt:08x};");
        let _ = writeln!(s, "  int unsigned cyc_{k} = 32'd0;");
        let _ = writeln!(s, "  always @({edge_kw} {clk_sig}) begin");
        let _ = writeln!(
            s,
            "    lfsr_{k} <= {{lfsr_{k}[30:0], lfsr_{k}[31] ^ lfsr_{k}[21] ^ lfsr_{k}[1] ^ lfsr_{k}[0]}};"
        );
        let _ = writeln!(s, "    if (rst_released) begin");
        let _ = writeln!(s, "      cyc_{k} <= cyc_{k} + 32'd1;");
        let _ = writeln!(s, "      if (cyc_{k} == 32'd{last_cyc}) done_{k} <= 1'b1;");
        let hi_q0 = k % 2 == 0;
        for (ti, (pname, pwidth, bit, is_pulse)) in targets.iter().enumerate() {
            let lhs = if *pwidth > 1 {
                format!("{pname}[{bit}]")
            } else {
                pname.clone()
            };
            let tap = ti % 29;
            if *is_pulse {
                let _ = writeln!(
                    s,
                    "      {lhs} <= (cyc_{k}[3:0] == 4'd0) ? lfsr_{k}[{tap}] : 1'b0;"
                );
            } else if *pwidth == 1 {
                let (e0, e1) = if hi_q0 {
                    (
                        format!("(lfsr_{k}[{}:{}] != 3'd0)", tap + 2, tap),
                        format!("(lfsr_{k}[{}:{}] == 3'd0)", tap + 2, tap),
                    )
                } else {
                    (
                        format!("(lfsr_{k}[{}:{}] == 3'd0)", tap + 2, tap),
                        format!("(lfsr_{k}[{}:{}] != 3'd0)", tap + 2, tap),
                    )
                };
                let _ = writeln!(
                    s,
                    "      if (cyc_{k} < 32'd{q1}) {lhs} <= {e0};\n      else if (cyc_{k} < 32'd{q2}) {lhs} <= {e1};\n      else if (cyc_{k} < 32'd{q3}) {lhs} <= lfsr_{k}[{tap}];\n      else {lhs} <= (cyc_{k}[3:0] == 4'd0) && lfsr_{k}[{tap}];"
                );
            } else {
                let bit_tap = ti % 32;
                let _ = writeln!(s, "      {lhs} <= lfsr_{k}[{bit_tap}];");
            }
        }
        if k == finish_lane {
            let _ = writeln!(
                s,
                "      if ({done_cond}) begin $display(\"@@CDC_SIM_DONE|seed=%0d\", tb_seed); $finish; end"
            );
        }
        let _ = writeln!(s, "    end\n  end");
    }

    let rst_hold = max_half * 12;
    let watchdog = max_half * (cycles as u64 + 64) * 3;
    let _ = writeln!(s, "  initial begin");
    let _ = writeln!(
        s,
        "    if ($value$plusargs(\"cdc_meta_seed=%d\", tb_seed)) begin"
    );
    for k in 0..stim_lanes.len() {
        let init_salt = 0x9e37_79b9u32.wrapping_mul((k as u32) + 1) | 1;
        let _ = writeln!(
            s,
            "      lfsr_{k} = ((32'h{init_salt:08x} ^ tb_seed) == 32'd0) ? 32'd1 : (32'h{init_salt:08x} ^ tb_seed);"
        );
    }
    let _ = writeln!(s, "    end");
    let _ = writeln!(
        s,
        "    if ($test$plusargs(\"cdc_vcd\")) begin $dumpfile(\"cdc_trace.vcd\"); $dumpvars(0, {TB_TOP}); end"
    );
    let _ = writeln!(s, "    #{rst_hold};");
    for (idx, p) in ports.iter().enumerate() {
        if !p.is_input {
            continue;
        }
        if let PortRole::Reset {
            ref bit_active_low,
            ref bit_const,
            ..
        } = p.role
        {
            if bit_const.iter().any(Option::is_none) {
                let w = p.width.max(1);
                let lit: String = (0..w)
                    .rev()
                    .map(|b| match bit_const.get(b).copied().flatten() {
                        Some(val) => {
                            if val {
                                '1'
                            } else {
                                '0'
                            }
                        }
                        None => {
                            if bit_active_low.get(b).copied().unwrap_or(true) {
                                '1'
                            } else {
                                '0'
                            }
                        }
                    })
                    .collect();
                let _ = writeln!(s, "    #7 {} = {w}'b{lit};", port_aliases[idx]);
            }
        }
    }
    let _ = writeln!(s, "    #{}; rst_released = 1'b1;", max_half * 4);
    let _ = writeln!(
        s,
        "    #{watchdog}; $display(\"@@CDC_SIM_WATCHDOG|seed=%0d\", tb_seed); $fatal(1, \"CDC simulation watchdog expired before completing {cycles} cycles\");"
    );
    let _ = writeln!(s, "  end");
    let _ = writeln!(s, "endmodule");
    s
}

fn tb_port_ident(idx: usize, raw_name: &str) -> String {
    let clean: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("__tb_p{idx}_{clean}")
}

fn port_bit_expr(aliases: &HashMap<&str, (&str, usize)>, name: &str, bit: usize) -> String {
    match aliases.get(name).copied() {
        Some((alias, w)) if w > 1 => format!("{alias}[{bit}]"),
        Some((alias, _)) => alias.to_string(),
        None => name.to_string(),
    }
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

fn tool_err(sim: &str, cycles: usize, msg: String, t0: Instant) -> DynamicSummary {
    DynamicSummary {
        outcome: DynamicOutcome::ToolError,
        simulator: sim.into(),
        cycles,
        seeds_run: 0,
        jitter_chains: 0,
        x_windows: 0,
        monitors: 0,
        activity_hits: 0,
        covered_obligations: BTreeSet::new(),
        violations: Vec::new(),
        log_tail: tail_lines(&msg, 12),
        elapsed_ms: t0.elapsed().as_millis() as u64,
    }
}

impl DynamicSummary {
    fn new(simulator: &str, cycles: usize, stats: &InstrumentStats) -> Self {
        Self {
            outcome: DynamicOutcome::Pass,
            simulator: simulator.into(),
            cycles,
            seeds_run: 0,
            jitter_chains: stats.jitter_chains,
            x_windows: stats.x_windows,
            monitors: stats.monitors + stats.x_check_flops,
            activity_hits: 0,
            covered_obligations: BTreeSet::new(),
            violations: Vec::new(),
            log_tail: String::new(),
            elapsed_ms: 0,
        }
    }

    fn finish(mut self, outcome: DynamicOutcome, log_tail: impl Into<String>, t0: Instant) -> Self {
        self.outcome = outcome;
        self.log_tail = log_tail.into();
        self.elapsed_ms = t0.elapsed().as_millis() as u64;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RunProfile;
    use crate::setup::census::{run_setup, SetupOptions};
    use crate::setup::sdc::SdcConstraints;

    #[test]
    fn render_auto_tb_preserves_sub_nanosecond_clock_period_ratios() {
        let raw_json = r#"{
            "modules": {
                "sub_ns_top": {
                    "ports": {
                        "clk_fast": { "direction": "input", "bits": [2] },
                        "clk_slow": { "direction": "input", "bits": [3] },
                        "d_in":     { "direction": "input", "bits": [4] }
                    },
                    "cells": {},
                    "netnames": {}
                }
            }
        }"#;
        let nl = Netlist::from_yosys_json_str(raw_json, "inline", Some("sub_ns_top")).unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk_fast -period 0.2 [get_ports clk_fast]\n\
             create_clock -name clk_slow -period 1.0 [get_ports clk_slow]\n\
             set_clock_groups -asynchronous -group {clk_fast} -group {clk_slow}\n\
             set_input_delay -clock clk_fast 0.05 [get_ports d_in]\n",
        )
        .unwrap();
        let setup = run_setup(
            &nl,
            None,
            Some(&sdc),
            SetupOptions {
                profile: RunProfile::Engineer,
                clock_trace_depth: 8,
            },
        );
        let tb = render_auto_tb(&nl, &setup, &[], 64);
        assert!(
            tb.contains("always #50 __tb_p0_clk_fast = ~__tb_p0_clk_fast;"),
            "expected 50 ps half-period for 0.2 ns fast clock:\n{tb}"
        );
        assert!(
            tb.contains("always #251 __tb_p1_clk_slow = ~__tb_p1_clk_slow;"),
            "expected ~5x (251 ps) half-period for 1.0 ns slow clock:\n{tb}"
        );
        assert!(
            tb.contains("if (cyc_0 == 32'd63) done_0 <= 1'b1;")
                && tb.contains("if (cyc_1 == 32'd63) done_1 <= 1'b1;")
                && tb.contains("if (done_0 && done_1)"),
            "completion must latch per-lane `done_*` and finish only after all active lanes reach 64 cycles:\n{tb}"
        );
    }

    #[test]
    fn render_auto_tb_holds_case_analysis_pinned_clocks_constant() {
        let raw_json = r#"{
            "modules": {
                "pinned_clk_top": {
                    "ports": {
                        "clk_func": { "direction": "input", "bits": [2] },
                        "clk_scan0": { "direction": "input", "bits": [3] },
                        "clk_scan1": { "direction": "input", "bits": [4] },
                        "d_in": { "direction": "input", "bits": [5] }
                    },
                    "cells": {},
                    "netnames": {}
                }
            }
        }"#;
        let nl = Netlist::from_yosys_json_str(raw_json, "inline", Some("pinned_clk_top")).unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk_func -period 10.0 [get_ports clk_func]\n\
             create_clock -name clk_scan0 -period 20.0 [get_ports clk_scan0]\n\
             create_clock -name clk_scan1 -period 20.0 [get_ports clk_scan1]\n\
             set_case_analysis 0 [get_ports clk_scan0]\n\
             set_case_analysis 1 [get_ports clk_scan1]\n\
             set_input_delay -clock clk_func 1.0 [get_ports d_in]\n",
        )
        .unwrap();
        let setup = run_setup(
            &nl,
            None,
            Some(&sdc),
            SetupOptions {
                profile: RunProfile::Engineer,
                clock_trace_depth: 8,
            },
        );
        let tb = render_auto_tb(&nl, &setup, &[], 64);
        assert!(tb.contains("logic __tb_p1_clk_scan0 = 1'b0;"), "{tb}");
        assert!(tb.contains("logic __tb_p2_clk_scan1 = 1'b1;"), "{tb}");
        assert!(tb.contains("__tb_p0_clk_func = ~__tb_p0_clk_func;"), "{tb}");
        assert!(
            !tb.contains("__tb_p1_clk_scan0 = ~__tb_p1_clk_scan0;"),
            "{tb}"
        );
        assert!(
            !tb.contains("__tb_p2_clk_scan1 = ~__tb_p2_clk_scan1;"),
            "{tb}"
        );
    }

    #[test]
    fn render_auto_tb_assigns_distinct_lfsr_taps_across_32_bit_input_bus() {
        let bits: Vec<u32> = (3..35).collect();
        let bits_json = serde_json::to_string(&bits).unwrap();
        let raw_json = format!(
            r#"{{
                "modules": {{
                    "bus32_top": {{
                        "ports": {{
                            "clk_a": {{ "direction": "input", "bits": [2] }},
                            "din": {{ "direction": "input", "bits": {bits_json} }}
                        }},
                        "cells": {{}},
                        "netnames": {{}}
                    }}
                }}
            }}"#
        );
        let nl = Netlist::from_yosys_json_str(&raw_json, "inline", Some("bus32_top")).unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             set_input_delay -clock clk_a 1.0 [get_ports {din*}]\n",
        )
        .unwrap();
        let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        let tb = render_auto_tb(&nl, &setup, &[], 64);
        for b in 0..32 {
            assert!(
                tb.contains(&format!("__tb_p1_din[{b}] <= lfsr_0[{b}];")),
                "missing distinct tap {b} in:\n{tb}"
            );
        }
    }

    #[test]
    fn render_auto_tb_preserves_per_lane_polarity_on_packed_reset_port() {
        let raw_json = r#"{
            "modules": {
                "mixed_rst_top": {
                    "ports": {
                        "clk_a": { "direction": "input", "bits": [2] },
                        "clk_b": { "direction": "input", "bits": [3] },
                        "rst":   { "direction": "input", "bits": [4, 5] },
                        "d_in":  { "direction": "input", "bits": [6] },
                        "q_out": { "direction": "output", "bits": [8] }
                    },
                    "cells": {
                        "ff_a": {
                            "hide_name": 0,
                            "type": "$adff",
                            "parameters": {
                                "WIDTH": "00000000000000000000000000000001",
                                "CLK_POLARITY": "1",
                                "ARST_POLARITY": "0",
                                "ARST_VALUE": "0"
                            },
                            "attributes": {},
                            "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
                            "connections": { "CLK": [2], "ARST": [4], "D": [6], "Q": [7] }
                        },
                        "ff_b": {
                            "hide_name": 0,
                            "type": "$adff",
                            "parameters": {
                                "WIDTH": "00000000000000000000000000000001",
                                "CLK_POLARITY": "1",
                                "ARST_POLARITY": "1",
                                "ARST_VALUE": "0"
                            },
                            "attributes": {},
                            "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
                            "connections": { "CLK": [3], "ARST": [5], "D": [7], "Q": [8] }
                        }
                    },
                    "netnames": {}
                }
            }
        }"#;
        let nl = Netlist::from_yosys_json_str(raw_json, "inline", Some("mixed_rst_top")).unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
             set_input_delay -clock clk_a 1.0 [get_ports d_in]\n",
        )
        .unwrap();
        let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        let tb = render_auto_tb(&nl, &setup, &[], 64);
        assert!(
            tb.contains("logic [1:0] __tb_p2_rst = 2'b10;"),
            "expected rst[0] asserted low and rst[1] asserted high at t=0:\n{tb}"
        );
        assert!(
            tb.contains("#7 __tb_p2_rst = 2'b01;"),
            "expected rst[0] released high and rst[1] released low:\n{tb}"
        );
    }

    #[test]
    fn render_auto_tb_escapes_dotted_dut_module_and_port_names() {
        let raw_json = r#"{
            "modules": {
                "pkg.top": {
                    "ports": {
                        "clk": { "direction": "input", "bits": [2] },
                        "data.in": { "direction": "input", "bits": [3] },
                        "out.q": { "direction": "output", "bits": [4] }
                    },
                    "cells": {},
                    "netnames": {}
                }
            }
        }"#;
        let nl = Netlist::from_yosys_json_str(raw_json, "inline", Some("pkg.top")).unwrap();
        let sdc =
            SdcConstraints::parse("create_clock -name clk -period 10.0 [get_ports clk]\n").unwrap();
        let setup = run_setup(&nl, None, Some(&sdc), SetupOptions::default());
        let tb = render_auto_tb(&nl, &setup, &[], 64);
        assert!(tb.contains("  \\pkg.top  u_dut ("), "{tb}");
        assert!(tb.contains(".\\data.in (__tb_p1_data_in)"), "{tb}");
        assert!(tb.contains(".\\out.q (__tb_p2_out_q)"), "{tb}");
    }

    #[test]
    fn render_auto_tb_fallback_clock_does_not_resolve_through_same_named_dut_port() {
        let raw_json = r#"{
            "modules": {
                "no_clk_top": {
                    "ports": {
                        "__tb_clk": { "direction": "input", "bits": [2] },
                        "out_q":    { "direction": "output", "bits": [2] }
                    },
                    "cells": {},
                    "netnames": {}
                }
            }
        }"#;
        let nl = Netlist::from_yosys_json_str(raw_json, "inline", Some("no_clk_top")).unwrap();
        let setup = run_setup(&nl, None, None, SetupOptions::default());
        let tb = render_auto_tb(&nl, &setup, &[], 64);
        assert!(tb.contains("always #10 __tb_clk = ~__tb_clk;"), "{tb}");
        assert!(tb.contains("always @(posedge __tb_clk) begin"), "{tb}");
        assert!(
            !tb.contains("always @(posedge __tb_p0___tb_clk)"),
            "fallback clock must not wait on same-named DUT data port alias:\n{tb}"
        );
        assert!(tb.contains("__tb_p0___tb_clk <="), "{tb}");
    }

    #[test]
    fn match_replayed_violations_requires_matching_sim_time() {
        let mk = |mon: &str, t: u64| DynamicViolation {
            rule_code: "CDC-015".into(),
            monitor_id: mon.into(),
            src_domain: "wclk".into(),
            dst_domain: "rclk".into(),
            sink: "fifo".into(),
            seed: 1,
            sim_time: t,
            vcd: None,
            src_loc: None,
        };
        let seed_viols = vec![mk("OBL-FIFO:0", 140)];
        assert_eq!(
            match_replayed_violations(&seed_viols, vec![mk("OBL-FIFO:0", 280)]),
            None
        );
        assert_eq!(
            match_replayed_violations(
                &seed_viols,
                vec![mk("OBL-FIFO:0", 140), mk("OBL-FIFO:1", 160)],
            ),
            None
        );
        assert_eq!(match_replayed_violations(&seed_viols, Vec::new()), None);
        let matched =
            match_replayed_violations(&seed_viols, vec![mk("OBL-FIFO:0", 140)]).expect("exact");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].sim_time, 140);
    }

    #[test]
    fn parse_sim_output_accepts_explicit_zero_time_and_recovers_escaped_monitor_metadata() {
        let monitors = HashMap::from([
            (
                "OBL-STAB:0".to_string(),
                MonitorMeta {
                    rule_code: "CDC-012".into(),
                    src_domain: "clk|src%0d".into(),
                    dst_domain: "clk|dst%s".into(),
                    sink: "pay|lane%0d_q".into(),
                    src_loc: Some("dut.sv:19".into()),
                },
            ),
            (
                "OBL-STAB:1".to_string(),
                MonitorMeta {
                    rule_code: "CDC-012".into(),
                    src_domain: "clk_a".into(),
                    dst_domain: "clk_b".into(),
                    sink: "pay_q".into(),
                    src_loc: Some("dut.sv:24".into()),
                },
            ),
        ]);
        let (viols, hits, cov) = parse_sim_output(
            "@@CDC_VIOLATION|OBL-STAB:0|seed=3|time=0\n\
             @@CDC_VIOLATION|OBL-STAB:0|time=15\n\
             @@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|pay_q|seed=3|time=20\n\
             @@CDC_ACT|OBL-STAB:0|4\n\
             @@CDC_ACT|OBL-UNEMITTED:9|7\n",
            3,
            &monitors,
        )
        .expect("valid compact and matching long-form violations");
        assert_eq!(viols.len(), 3);
        assert_eq!(viols[0].rule_code, "CDC-012");
        assert_eq!(viols[0].src_domain, "clk|src%0d");
        assert_eq!(viols[0].dst_domain, "clk|dst%s");
        assert_eq!(viols[0].sink, "pay|lane%0d_q");
        assert_eq!(viols[0].src_loc.as_deref(), Some("dut.sv:19"));
        assert_eq!(viols[0].seed, 3);
        assert_eq!(viols[0].sim_time, 0);
        assert_eq!(viols[1].seed, 3);
        assert_eq!(viols[1].sim_time, 15);
        assert_eq!(viols[2].monitor_id, "OBL-STAB:1");
        assert_eq!(viols[2].sim_time, 20);
        assert_eq!(hits, 4);
        assert_eq!(cov, BTreeSet::from(["OBL-STAB:0".to_string()]));

        for bad in [
            "@@CDC_VIOLATION|OBL-STAB:0|seed=3\n",
            "@@CDC_VIOLATION|OBL-STAB:0|seed=9|time=0\n",
            "@@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|pay_q|seed=9|time=10\n",
            "@@CDC_VIOLATION|OBL-UNKNOWN:1|seed=3|time=5\n",
            "@@CDC_VIOLATION|CDC-012|OBL-UNKNOWN:1|clk_a|clk_b|pay_q|seed=3|time=5\n",
            "@@CDC_VIOLATION|CDC-014|OBL-STAB:1|clk_a|clk_b|pay_q|seed=3|time=5\n",
            "@@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|wrong_sink|seed=3|time=5\n",
            "@@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|pay_q|extra|time=5\n",
            "@@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|pay_q|seed=3\n",
            "@@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|pay_q|seed=3|time=abc\n",
            "@@CDC_VIOLATION|CDC-012|OBL-STAB:1|clk_a|clk_b|pay_q|seed=bad|time=10\n",
            "@@CDC_ACT|OBL-STAB:0|nan\n",
        ] {
            assert!(
                parse_sim_output(bad, 3, &monitors).is_err(),
                "expected parse error for `{bad}`"
            );
        }
    }
}
