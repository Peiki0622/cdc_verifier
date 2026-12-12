//! SBY subprocess runner, bounded worker pool, verified cutpoint over-approximation,
//! batched per-subgroup full-cone cover verification, exact full-cone refinement, and honest classification.

use super::equiv_groups::EquivPlan;
use super::harness::{
    build_batched_observer_cover_harness, build_obligation_harness_for_cone,
    build_probed_netlist_json_mode, default_cut_mode, obligation_probes, CutMode, HARNESS_TOP,
};
use super::{FormalObligation, FormalOutcome, FormalResult, FormalRunOptions, ObligationKind};
use crate::config::{FormalSolver, MAX_BMC_DEPTH, MIN_BMC_DEPTH};
use crate::eda::runner::{allocate_witness_dir, enforce_cpu_cap, run_command, vcd_has_timestamps};
use crate::eda::toolchain::resolve_binary;
use crate::ir::netlist::Netlist;
use crate::setup::census::SetupResult;
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbyStatus {
    Pass,
    Fail,
    Unknown,
    Timeout,
    Error,
}

#[derive(Debug, Clone)]
pub struct SbyRun {
    pub status: SbyStatus,
    pub vcd: Option<PathBuf>,
    pub cover_hits: usize,
    pub reached_labels: HashSet<String>,
    pub elapsed_ms: u64,
    pub log_tail: String,
}

impl SbyRun {
    fn failed(status: SbyStatus, msg: String) -> Self {
        Self {
            status,
            vcd: None,
            cover_hits: 0,
            reached_labels: HashSet::new(),
            elapsed_ms: 0,
            log_tail: msg,
        }
    }
}

fn mk_result(
    obl: &FormalObligation,
    outcome: FormalOutcome,
    engine: impl Into<String>,
    elapsed_ms: u64,
    vcd: Option<String>,
    cover_hits: usize,
    log_tail: impl Into<String>,
) -> FormalResult {
    FormalResult {
        obligation_id: obl.id.clone(),
        kind: obl.kind,
        src_domain: obl.src_domain.clone(),
        dst_domain: obl.dst_domain.clone(),
        sink: obl.sink.clone(),
        outcome,
        engine: engine.into(),
        elapsed_ms,
        vcd,
        cover_hits,
        log_tail: log_tail.into(),
        src_loc: obl.src_loc.clone(),
    }
}

fn task_timeout(per_sec: u64, deadline: Instant) -> Option<Duration> {
    let rem = deadline.checked_duration_since(Instant::now())?;
    if rem.is_zero() {
        return None;
    }
    Some(Duration::from_secs(per_sec.max(1)).min(rem))
}

pub(crate) fn extract_cover_label(line: &str) -> Option<&str> {
    let idx = line.find("Reached cover statement")?;
    let (_, after_at) = line[idx..].split_once(" at ")?;
    let (_, rest) = after_at.split_once(": ")?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    // Match `sby_engine_smtbmc.py`: `at <mod>: <loc_or_cell>(?: (<cell>))?` -> `match[3] or match[2]`.
    let mut parts = rest.split_whitespace();
    let first = parts.next()?;
    if let Some(second) = parts.next() {
        if parts.next().is_none()
            && second.starts_with('(')
            && second.ends_with(')')
            && second.len() > 2
        {
            let inner = second[1..second.len() - 1].trim_start_matches('\\');
            if !inner.is_empty() {
                return Some(inner);
            }
        }
    }
    let fallback = first.trim_start_matches('\\');
    (!fallback.is_empty()).then_some(fallback)
}

/// Return `true` when `probed_json` contains any small writable `$mem_v2` with an asynchronous
/// read port (`WR_PORTS > 0`, `SIZE <= 64`, `RD_CLK_ENABLE` has `'0'`). Under Yosys `multiclock on`
/// (`clk2fflogic`), an unmapped async-read RAM whose `RD_DATA` feeds back combinationally into its
/// own synchronous `WR_EN`/`WR_DATA` triggers a spurious `write_smt2` logic-loop error; lowering
/// via `memory_map -formal` avoids the cell-level false cycle while preserving exact semantics.
fn probed_json_has_small_async_read_ram(probed_json: &Value) -> bool {
    let Some(modules) = probed_json.get("modules").and_then(Value::as_object) else {
        return false;
    };
    for mval in modules.values() {
        let Some(cells) = mval.get("cells").and_then(Value::as_object) else {
            continue;
        };
        for cval in cells.values() {
            if cval.get("type").and_then(Value::as_str) != Some("$mem_v2") {
                continue;
            }
            let Some(params) = cval.get("parameters").and_then(Value::as_object) else {
                continue;
            };
            let wr_ports = params
                .get("WR_PORTS")
                .and_then(Value::as_str)
                .and_then(crate::ir::netlist::parse_yosys_bitstring_u64)
                .unwrap_or(0);
            let rd_ports = params
                .get("RD_PORTS")
                .and_then(Value::as_str)
                .and_then(crate::ir::netlist::parse_yosys_bitstring_u64)
                .unwrap_or(0);
            let size = params
                .get("SIZE")
                .and_then(Value::as_str)
                .and_then(crate::ir::netlist::parse_yosys_bitstring_u64)
                .unwrap_or(0);
            let rd_clk_en = params
                .get("RD_CLK_ENABLE")
                .and_then(Value::as_str)
                .unwrap_or("");
            if wr_ports > 0 && rd_ports > 0 && size <= 64 && rd_clk_en.contains('0') {
                return true;
            }
        }
    }
    false
}

/// Shared Yosys frontend command block used across `task.sby` and `pdr.sby`.
fn formal_frontend_cmds(map_memories: bool) -> String {
    let mut cmds = vec![
        format!("hierarchy -top {HARNESS_TOP}"),
        "proc".into(),
        "flatten".into(),
        "opt -fast".into(),
    ];
    if map_memories {
        cmds.push("memory_map -formal".into());
    }
    cmds.push("opt_clean -purge".into());
    cmds.push(format!("prep -top {HARNESS_TOP}"));
    cmds.join("\n")
}

#[derive(Debug, Clone)]
struct SelectedSolver {
    name: &'static str,
    bin: Option<PathBuf>,
}

/// Build a `PATH=...` environment entry with `abs_sby_bin`'s parent directory and optional
/// `solver_bin`'s parent directory prepended ahead of absolutized inherited `PATH` entries.
pub fn child_path_env(abs_sby_bin: &Path, solver_bin: Option<&Path>) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_parent = |bin: &Path| {
        let abs = crate::eda::toolchain::absolutize_preserving_filename(bin.to_path_buf());
        if let Some(bin_dir) = abs.parent().filter(|p| !p.as_os_str().is_empty()) {
            let d = bin_dir.to_path_buf();
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    };
    push_parent(abs_sby_bin);
    if let Some(sb) = solver_bin {
        push_parent(sb);
    }
    if let Some(raw_path) = std::env::var_os("PATH") {
        for entry in std::env::split_paths(&raw_path) {
            if !entry.as_os_str().is_empty() {
                let abs = std::path::absolute(&entry).unwrap_or(entry);
                if !dirs.contains(&abs) {
                    dirs.push(abs);
                }
            }
        }
    }
    let joined = std::env::join_paths(&dirs)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            dirs.iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(":")
        });
    format!("PATH={joined}")
}

fn merge_stream_evidence(
    run: &mut SbyRun,
    dir: &Path,
    ev: crate::eda::runner::StreamFormalEvidence,
) {
    run.cover_hits = run.cover_hits.max(ev.cover_hits);
    run.reached_labels.extend(ev.reached_labels);
    if run.vcd.is_none() {
        run.vcd = ev
            .trace_paths
            .iter()
            .map(|p| dir.join(p))
            .find(|p| p.is_file());
    }
}

fn run_sby_task(
    sby_bin: &Path,
    solver_bin: Option<&Path>,
    dir: &Path,
    file: &str,
    task: &str,
    timeout: Duration,
) -> SbyRun {
    let abs_sby = crate::eda::toolchain::absolutize_preserving_filename(sby_bin.to_path_buf());
    let path_env = child_path_env(&abs_sby, solver_bin);
    let args = vec![
        path_env,
        abs_sby.display().to_string(),
        "-f".to_string(),
        file.to_string(),
        task.to_string(),
    ];
    match run_command("env", &args, Some(dir), timeout) {
        Ok(out) => {
            let text = format!("{}\n{}", out.stdout, out.stderr);
            let mut run = parse_log(&text, dir, out.timed_out);
            merge_stream_evidence(&mut run, dir, out.formal_evidence);
            run.status = reconcile_sby_exit_code(run.status, out.exit_code, out.timed_out);
            run.elapsed_ms = out.elapsed_ms;
            run
        }
        Err(e) => SbyRun::failed(SbyStatus::Error, e.to_string()),
    }
}

fn expected_sby_exit_code(status: SbyStatus) -> Option<i32> {
    match status {
        SbyStatus::Pass => Some(0),
        SbyStatus::Fail => Some(2),
        SbyStatus::Unknown => Some(4),
        SbyStatus::Timeout => Some(8),
        SbyStatus::Error => None,
    }
}

fn reconcile_sby_exit_code(status: SbyStatus, exit_code: i32, timed_out: bool) -> SbyStatus {
    if timed_out {
        return SbyStatus::Timeout;
    }
    match expected_sby_exit_code(status) {
        Some(want) if exit_code == want => status,
        _ => SbyStatus::Error,
    }
}

fn parse_done_banner(line: &str) -> Option<SbyStatus> {
    let pos = line.find("DONE (")?;
    let rest = &line[pos + 6..];
    let end = rest.find(')')?;
    let mut parts = rest[..end].split(',');
    let status = match parts.next().unwrap_or("").trim() {
        "PASS" => SbyStatus::Pass,
        "FAIL" => SbyStatus::Fail,
        "UNKNOWN" => SbyStatus::Unknown,
        "TIMEOUT" => SbyStatus::Timeout,
        _ => return Some(SbyStatus::Error),
    };
    let rc_ok = parts
        .next()
        .and_then(|p| p.trim().strip_prefix("rc="))
        .and_then(|n| n.parse::<i32>().ok())
        .is_some_and(|rc| expected_sby_exit_code(status) == Some(rc));
    Some(if rc_ok && parts.next().is_none() {
        status
    } else {
        SbyStatus::Error
    })
}

pub fn parse_smtbmc_cover_log(text: &str, exit_code: i32, timed_out: bool) -> SbyRun {
    let mut banner_status = None;
    let mut cover_hits = 0usize;
    let mut reached_labels = HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("##") {
            if trimmed.ends_with("Status: PASSED") {
                banner_status = Some(SbyStatus::Pass);
            } else if trimmed.ends_with("Status: FAILED") {
                banner_status = Some(SbyStatus::Fail);
            }
        }
        if line.contains("Reached cover statement") {
            cover_hits += 1;
            if let Some(lbl) = extract_cover_label(line) {
                reached_labels.insert(lbl.to_string());
            }
        }
    }
    let status = if timed_out {
        SbyStatus::Timeout
    } else {
        match (banner_status, exit_code) {
            (Some(SbyStatus::Pass), 0) => SbyStatus::Pass,
            (Some(SbyStatus::Fail), 1) => SbyStatus::Fail,
            _ => SbyStatus::Error,
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(12)..].join("\n");
    SbyRun {
        status,
        vcd: None,
        cover_hits,
        reached_labels,
        elapsed_ms: 0,
        log_tail: tail,
    }
}

/// Run `mode cover` directly via `yosys` + `yosys-smtbmc -c` without SBY's hardcoded
/// `--dump-yw` / `--dump-vlogtb` / `--dump-smtc` witness extraction, strictly bounded by `deadline`.
fn run_cover_without_dump(
    sby_bin: &Path,
    dir: &Path,
    solver: &SelectedSolver,
    depth: usize,
    max_dur: Duration,
    deadline: Instant,
    map_memories: bool,
) -> SbyRun {
    let Some(rem0) = deadline.checked_duration_since(Instant::now()) else {
        return SbyRun::failed(SbyStatus::Timeout, "global formal deadline reached".into());
    };
    let step_budget = max_dur.min(rem0);
    if step_budget.is_zero() {
        return SbyRun::failed(SbyStatus::Timeout, "global formal deadline reached".into());
    }
    let call_deadline = Instant::now() + step_budget;

    let abs_sby = crate::eda::toolchain::absolutize_preserving_filename(sby_bin.to_path_buf());
    let sibling = |name: &str| -> Option<PathBuf> {
        abs_sby
            .parent()
            .map(|p| p.join(name))
            .filter(|p| p.is_file())
            .or_else(|| resolve_binary(name))
    };
    let (Some(yosys_bin), Some(smtbmc_bin)) = (sibling("yosys"), sibling("smtbmc").or_else(|| sibling("yosys-smtbmc"))) else {
        return run_sby_task(
            &abs_sby,
            solver.bin.as_deref(),
            dir,
            "task.sby",
            "cover",
            step_budget,
        );
    };

    let start = Instant::now();
    let mem_map = if map_memories {
        "memory_map -formal; "
    } else {
        ""
    };
    let ys_script = format!(
        "read_json dut_probed.json; \
         read -formal -sv harness.sv; \
         hierarchy -top {HARNESS_TOP}; \
         proc; \
         flatten; \
         opt_dff -keepdc -simple-dffe; \
         splitcells; \
         opt_clean -purge; \
         opt -fast; \
         {mem_map}\
         opt_clean -purge; \
         prep -top {HARNESS_TOP}; \
         scc -select; simplemap; select -clear; \
         memory_nordff; \
         clk2fflogic; \
         opt_clean; \
         formalff -setundef -clk2ff -ff2anyinit -hierarchy; \
         chformal -live -fair -assert -remove; \
         opt_clean; \
         check; \
         setundef -undriven -anyseq; \
         opt -fast; \
         rename -witness; \
         opt_clean; \
         hierarchy -smtcheck; \
         delete */t:$print; \
         formalff -assume; \
         dffunmap; \
         write_smt2 cover_model.smt2"
    );
    let ys_args = vec!["-q".to_string(), "-p".to_string(), ys_script];
    let ys_out = match run_command(
        &yosys_bin.to_string_lossy(),
        &ys_args,
        Some(dir),
        step_budget,
    ) {
        Ok(o) => o,
        Err(e) => return SbyRun::failed(SbyStatus::Error, e.to_string()),
    };
    if ys_out.timed_out {
        return SbyRun::failed(SbyStatus::Timeout, "yosys cover lowering timed out".into());
    }
    if ys_out.exit_code != 0 || !dir.join("cover_model.smt2").is_file() {
        return SbyRun::failed(
            SbyStatus::Error,
            format!("{}\n{}", ys_out.stdout, ys_out.stderr),
        );
    }

    let Some(rem) = call_deadline.checked_duration_since(Instant::now()) else {
        return SbyRun::failed(
            SbyStatus::Timeout,
            "cover budget exhausted during lowering".into(),
        );
    };
    if rem.is_zero() {
        return SbyRun::failed(
            SbyStatus::Timeout,
            "cover budget exhausted during lowering".into(),
        );
    }

    let path_env = child_path_env(&abs_sby, solver.bin.as_deref());
    let mut smt_args = vec![
        path_env,
        smtbmc_bin.display().to_string(),
        "-s".into(),
        solver.name.into(),
        "--presat".into(),
    ];
    // Match `sby_engine_smtbmc.py`: `--unroll` defaults to off for Z3 and on for Bitwuzla/others.
    if !solver.name.eq_ignore_ascii_case("z3") {
        smt_args.push("--unroll".into());
    }
    smt_args.extend([
        "-c".into(),
        "--noprogress".into(),
        "-t".into(),
        depth.to_string(),
        "cover_model.smt2".into(),
    ]);
    match run_command("env", &smt_args, Some(dir), rem) {
        Ok(out) => {
            let text = format!("{}\n{}", out.stdout, out.stderr);
            let mut run = parse_smtbmc_cover_log(&text, out.exit_code, out.timed_out);
            merge_stream_evidence(&mut run, dir, out.formal_evidence);
            run.elapsed_ms = start.elapsed().as_millis() as u64;
            run
        }
        Err(e) => SbyRun::failed(SbyStatus::Error, e.to_string()),
    }
}

pub fn parse_log(text: &str, dir: &Path, timed_out: bool) -> SbyRun {
    let mut status = None;
    let mut vcd = None;
    let mut cover_hits = 0usize;
    let mut reached_labels = HashSet::new();
    for line in text.lines() {
        if let Some(pos) = line.find("DONE (") {
            status = Some(parse_done_banner(&line[pos..]).unwrap_or(SbyStatus::Error));
        }
        if line.contains("counterexample trace") && vcd.is_none() {
            if let Some(p) = line.rsplit(": ").next() {
                let cand = dir.join(p.trim());
                if cand.is_file() {
                    vcd = Some(cand);
                }
            }
        }
        if line.contains("Reached cover statement") {
            cover_hits += 1;
            if let Some(lbl) = extract_cover_label(line) {
                reached_labels.insert(lbl.to_string());
            }
        }
    }
    let status = if timed_out {
        SbyStatus::Timeout
    } else {
        status.unwrap_or(SbyStatus::Error)
    };
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(12)..].join("\n");
    SbyRun {
        status,
        vcd,
        cover_hits,
        reached_labels,
        elapsed_ms: 0,
        log_tail: tail,
    }
}

/// Combine BMC / k-induction / cover runs into one honest outcome.
///
/// A passing proof whose cover never fired is vacuous and is reported `Unknown`.
pub fn classify(bmc: &SbyRun, prove: Option<&SbyRun>, cover: Option<&SbyRun>) -> FormalOutcome {
    match bmc.status {
        SbyStatus::Fail => return FormalOutcome::Counterexample,
        SbyStatus::Timeout => return FormalOutcome::Timeout,
        SbyStatus::Error => return FormalOutcome::ToolError,
        SbyStatus::Unknown => return FormalOutcome::Unknown,
        SbyStatus::Pass => {}
    }
    let prove_outcome = match prove.map(|p| p.status) {
        Some(SbyStatus::Fail) => return FormalOutcome::Counterexample,
        Some(SbyStatus::Timeout) => return FormalOutcome::Timeout,
        Some(SbyStatus::Error) => return FormalOutcome::ToolError,
        Some(SbyStatus::Pass) => FormalOutcome::Proven,
        None | Some(SbyStatus::Unknown) => FormalOutcome::BoundedPass,
    };
    let Some(c) = cover else {
        return FormalOutcome::Unknown;
    };
    match c.status {
        SbyStatus::Timeout => FormalOutcome::Timeout,
        SbyStatus::Error => FormalOutcome::ToolError,
        SbyStatus::Pass if c.cover_hits > 0 => prove_outcome,
        _ => FormalOutcome::Unknown,
    }
}

fn run_selected_prove<F>(
    try_prove: bool,
    timeout_sec: u64,
    deadline: Instant,
    runner: F,
) -> Result<Option<SbyRun>, FormalOutcome>
where
    F: FnOnce(Duration) -> SbyRun,
{
    if !try_prove {
        return Ok(None);
    }
    let Some(p_to) = task_timeout(timeout_sec.clamp(4, 10), deadline) else {
        return Err(FormalOutcome::Timeout);
    };
    Ok(Some(runner(p_to)))
}

fn sanitize_id(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn derived_bmc_depth(opts: &FormalRunOptions, depth_hint: usize) -> Result<usize, String> {
    if !(MIN_BMC_DEPTH..=MAX_BMC_DEPTH).contains(&opts.bmc_depth) {
        return Err(format!(
            "formal bmc_depth {} must be between {MIN_BMC_DEPTH} and {MAX_BMC_DEPTH}",
            opts.bmc_depth
        ));
    }
    if !(1..=12).contains(&opts.min_reset_edges) {
        return Err(format!(
            "formal min_reset_edges {} must be between 1 and 12",
            opts.min_reset_edges
        ));
    }
    let extra_rst_steps = (opts.min_reset_edges.saturating_sub(2) as usize)
        .checked_mul(2)
        .ok_or_else(|| "formal reset step count overflow".to_string())?;
    let depth = opts
        .bmc_depth
        .max(depth_hint)
        .checked_add(extra_rst_steps)
        .ok_or_else(|| "derived formal BMC depth overflow".to_string())?;
    let _ = depth
        .checked_mul(2)
        .ok_or_else(|| "derived formal replay depth overflow".to_string())?;
    Ok(depth)
}

fn render_sby_file(
    solver: &str,
    bmc_depth: usize,
    prove_depth: usize,
    map_memories: bool,
) -> String {
    let fe = formal_frontend_cmds(map_memories);
    format!(
        "[tasks]\nbmc\ncover\nprove\n\n\
         [options]\nmulticlock on\n\
         bmc: mode bmc\nbmc: depth {bmc_depth}\n\
         cover: mode cover\ncover: depth {bmc_depth}\ncover: vcd off\n\
         prove: mode prove\nprove: depth {prove_depth}\n\n\
         [engines]\nsmtbmc {solver}\n\n\
         [script]\n\
         read_json dut_probed.json\n\
         read -formal -sv harness.sv\n\
         {fe}\n\n\
         [files]\ndut_probed.json\nharness.sv\n"
    )
}

/// Shared formal-safe bit-level lowering (`memory_map -formal` + `setundef -undriven -anyseq`
/// prior to optimization) used identically by `env_cov` and `pdr` for quiescent Gray checks.
fn render_quiescent_pdr_sby(
    solver: &str,
    env_depth: usize,
    bmc_depth: usize,
    replay_depth: usize,
    map_memories: bool,
) -> String {
    const BIT_LOWERING: [&str; 6] = [
        "memory_map -formal",
        "setundef -undriven -anyseq",
        "techmap",
        "opt -fast",
        "setundef -undriven -anyseq",
        "opt_clean -purge",
    ];
    let fe = formal_frontend_cmds(map_memories);
    let mut lowering = String::new();
    for task in ["env_cov", "pdr"] {
        for cmd in BIT_LOWERING {
            lowering.push_str(task);
            lowering.push_str(": ");
            lowering.push_str(cmd);
            lowering.push('\n');
        }
    }
    format!(
        "[tasks]\nenv_cov\npdr\nbmc\nreplay\n\n\
         [options]\nmulticlock on\n\
         env_cov: mode cover\nenv_cov: depth {env_depth}\nenv_cov: vcd off\n\
         pdr: mode prove\n\
         bmc: mode bmc\nbmc: depth {bmc_depth}\n\
         replay: mode bmc\nreplay: depth {replay_depth}\n\n\
         [engines]\nenv_cov: smtbmc {solver}\npdr: abc pdr\nbmc: smtbmc {solver}\nreplay: smtbmc {solver}\n\n\
         [script]\n\
         read_json dut_probed.json\n\
         env_cov: read -formal -sv harness_env.sv\n\
         pdr: read -formal -sv harness.sv\n\
         bmc: read -formal -sv harness.sv\n\
         replay: read -formal -sv harness.sv\n\
         {fe}\n\
         {lowering}\n\
         [files]\ndut_probed.json\n\
         env_cov: harness_env.sv\n\
         pdr: harness.sv\n\
         bmc: harness.sv\n\
         replay: harness.sv\n"
    )
}

fn render_env_cover_harness(harness_sv: &str) -> String {
    let mut out = String::with_capacity(harness_sv.len() + 32);
    for line in harness_sv.lines() {
        if let Some(pos) = line.find("cover (") {
            out.push_str(&line[..pos]);
            out.push_str("cover (armed);\n");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn write_sby_work_files(
    work_dir: &Path,
    probed_json: &Value,
    harness_sv: &str,
    sby_filename: &str,
    sby_text: &str,
) -> Result<(), String> {
    fs::create_dir_all(work_dir).map_err(|e| format!("create `{}`: {e}", work_dir.display()))?;
    let json_bytes =
        serde_json::to_vec(probed_json).map_err(|e| format!("serialize dut_probed.json: {e}"))?;
    for (name, bytes) in [
        ("dut_probed.json", json_bytes.as_slice()),
        ("harness.sv", harness_sv.as_bytes()),
        (sby_filename, sby_text.as_bytes()),
    ] {
        let p = work_dir.join(name);
        fs::write(&p, bytes).map_err(|e| format!("write `{}`: {e}", p.display()))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_quiescent_gray_pdr(
    sby_bin: &Path,
    work_dir: &Path,
    probed_json: &Value,
    harness_sv: &str,
    solver: &SelectedSolver,
    bmc_depth: usize,
    timeout_sec: u64,
    deadline: Instant,
    bmc_already_passed: bool,
) -> Result<(FormalOutcome, Option<PathBuf>, usize, String), String> {
    if Instant::now() >= deadline {
        return Ok((
            FormalOutcome::Timeout,
            None,
            0,
            "global formal time budget exhausted".into(),
        ));
    }
    let replay_depth = bmc_depth
        .checked_mul(2)
        .ok_or_else(|| format!("formal replay depth overflow for bmc_depth={bmc_depth}"))?
        .max(24);
    // Unconditionally refresh work files so reused `--keep-work` directories never verify stale artifacts.
    write_sby_work_files(
        work_dir,
        probed_json,
        harness_sv,
        "pdr.sby",
        &render_quiescent_pdr_sby(solver.name, bmc_depth.max(16), bmc_depth, replay_depth, false),
    )?;
    let env_path = work_dir.join("harness_env.sv");
    fs::write(&env_path, render_env_cover_harness(harness_sv))
        .map_err(|e| format!("write `{}`: {e}", env_path.display()))?;

    let Some(env_to) = task_timeout(timeout_sec.max(5), deadline) else {
        return Ok((
            FormalOutcome::Timeout,
            None,
            0,
            "global formal time budget exhausted".into(),
        ));
    };
    let env_cov = run_sby_task(
        sby_bin,
        solver.bin.as_deref(),
        work_dir,
        "pdr.sby",
        "env_cov",
        env_to,
    );
    match env_cov.status {
        SbyStatus::Timeout => Ok((FormalOutcome::Timeout, None, 0, env_cov.log_tail)),
        SbyStatus::Error => Ok((FormalOutcome::ToolError, None, 0, env_cov.log_tail)),
        SbyStatus::Pass if env_cov.cover_hits > 0 => {
            let Some(pdr_to) = task_timeout(timeout_sec.clamp(5, 15), deadline) else {
                return Ok((
                    FormalOutcome::Timeout,
                    None,
                    0,
                    "global formal time budget exhausted".into(),
                ));
            };
            let pdr = run_sby_task(
                sby_bin,
                solver.bin.as_deref(),
                work_dir,
                "pdr.sby",
                "pdr",
                pdr_to,
            );
            match pdr.status {
                SbyStatus::Pass => Ok((FormalOutcome::Proven, None, 0, pdr.log_tail)),
                SbyStatus::Fail => {
                    let Some(rep_to) = task_timeout(timeout_sec.max(5), deadline) else {
                        return Ok((
                            FormalOutcome::Timeout,
                            None,
                            0,
                            "global formal time budget exhausted".into(),
                        ));
                    };
                    // Confirm any lowered AIGER failure via bounded word-level SMT BMC.
                    let rep = run_sby_task(
                        sby_bin,
                        solver.bin.as_deref(),
                        work_dir,
                        "pdr.sby",
                        "replay",
                        rep_to,
                    );
                    match rep.status {
                        SbyStatus::Fail => {
                            Ok((FormalOutcome::Counterexample, rep.vcd, 0, rep.log_tail))
                        }
                        SbyStatus::Timeout => Ok((FormalOutcome::Timeout, None, 0, rep.log_tail)),
                        SbyStatus::Error => Ok((FormalOutcome::ToolError, None, 0, rep.log_tail)),
                        SbyStatus::Pass | SbyStatus::Unknown => Ok((
                            FormalOutcome::Unknown,
                            None,
                            0,
                            format!("{}\n--- replay ---\n{}", pdr.log_tail, rep.log_tail),
                        )),
                    }
                }
                SbyStatus::Timeout => {
                    if bmc_already_passed {
                        Ok((FormalOutcome::BoundedPass, None, 0, pdr.log_tail))
                    } else if let Some(bmc_to) = task_timeout(timeout_sec.max(5), deadline) {
                        // PDR timed out on unbounded induction; run bounded SMT BMC at `bmc_depth`
                        // so deep/wide quiescent Gray counters fall back cleanly to BoundedPass/CEX.
                        let rep = run_sby_task(
                            sby_bin,
                            solver.bin.as_deref(),
                            work_dir,
                            "pdr.sby",
                            "bmc",
                            bmc_to,
                        );
                        match rep.status {
                            SbyStatus::Pass => Ok((FormalOutcome::BoundedPass, None, 0, rep.log_tail)),
                            SbyStatus::Fail => {
                                Ok((FormalOutcome::Counterexample, rep.vcd, 0, rep.log_tail))
                            }
                            SbyStatus::Timeout => Ok((FormalOutcome::Timeout, None, 0, rep.log_tail)),
                            SbyStatus::Error => Ok((FormalOutcome::ToolError, None, 0, rep.log_tail)),
                            SbyStatus::Unknown => Ok((FormalOutcome::Unknown, None, 0, rep.log_tail)),
                        }
                    } else {
                        Ok((FormalOutcome::Timeout, None, 0, pdr.log_tail))
                    }
                }
                SbyStatus::Error => Ok((FormalOutcome::ToolError, None, 0, pdr.log_tail)),
                SbyStatus::Unknown => Ok((FormalOutcome::Unknown, None, 0, pdr.log_tail)),
            }
        }
        _ => Ok((FormalOutcome::Unknown, None, 0, env_cov.log_tail)),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_single_attempt(
    sby_bin: &Path,
    work_dir: &Path,
    probed_json: &Value,
    harness_sv: &str,
    solver: &SelectedSolver,
    bmc_depth: usize,
    try_prove: bool,
    allow_quiescent_pdr: bool,
    timeout_sec: u64,
    deadline: Instant,
) -> Result<(FormalOutcome, Option<PathBuf>, usize, String), String> {
    if Instant::now() >= deadline {
        return Ok((
            FormalOutcome::Timeout,
            None,
            0,
            "global formal time budget exhausted".into(),
        ));
    }
    write_sby_work_files(
        work_dir,
        probed_json,
        harness_sv,
        "task.sby",
        &render_sby_file(solver.name, bmc_depth, 8, false),
    )?;

    let Some(bmc_to) = task_timeout(timeout_sec.max(5), deadline) else {
        return Ok((
            FormalOutcome::Timeout,
            None,
            0,
            "global formal time budget exhausted".into(),
        ));
    };
    let mut bmc = run_sby_task(
        sby_bin,
        solver.bin.as_deref(),
        work_dir,
        "task.sby",
        "bmc",
        bmc_to,
    );
    let mut use_mem_map = false;
    if bmc.status == SbyStatus::Error
        && bmc.log_tail.contains("Found logic loop")
        && probed_json_has_small_async_read_ram(probed_json)
    {
        use_mem_map = true;
        write_sby_work_files(
            work_dir,
            probed_json,
            harness_sv,
            "task.sby",
            &render_sby_file(solver.name, bmc_depth, 8, true),
        )?;
        if let Some(retry_to) = task_timeout(timeout_sec.max(5), deadline) {
            bmc = run_sby_task(
                sby_bin,
                solver.bin.as_deref(),
                work_dir,
                "task.sby",
                "bmc",
                retry_to,
            );
        }
    }
    if bmc.status != SbyStatus::Pass {
        let outcome = classify(&bmc, None, None);
        return Ok((outcome, bmc.vcd, 0, bmc.log_tail));
    }

    let per_dur = Duration::from_secs(timeout_sec.max(5));
    let mut cover = run_cover_without_dump(
        sby_bin,
        work_dir,
        solver,
        bmc_depth,
        per_dur,
        deadline,
        use_mem_map,
    );
    if !use_mem_map
        && cover.status == SbyStatus::Error
        && cover.log_tail.contains("Found logic loop")
        && probed_json_has_small_async_read_ram(probed_json)
    {
        cover = run_cover_without_dump(
            sby_bin, work_dir, solver, bmc_depth, per_dur, deadline, true,
        );
    }
    if cover.cover_hits == 0 {
        if allow_quiescent_pdr && cover.status == SbyStatus::Fail {
            return run_quiescent_gray_pdr(
                sby_bin,
                work_dir,
                probed_json,
                harness_sv,
                solver,
                bmc_depth,
                timeout_sec,
                deadline,
                true,
            );
        }
        let outcome = classify(&bmc, None, Some(&cover));
        return Ok((outcome, None, 0, cover.log_tail));
    }

    let prove = match run_selected_prove(try_prove, timeout_sec, deadline, |p_to| {
        run_sby_task(
            sby_bin,
            solver.bin.as_deref(),
            work_dir,
            "task.sby",
            "prove",
            p_to,
        )
    }) {
        Ok(Some(p)) if p.status == SbyStatus::Timeout => None,
        Ok(p) => p,
        Err(FormalOutcome::Timeout) => None,
        Err(outcome) => {
            return Ok((
                outcome,
                None,
                cover.cover_hits,
                "global formal time budget exhausted".into(),
            ));
        }
    };
    let vcd = prove
        .as_ref()
        .and_then(|p| p.vcd.clone())
        .or(bmc.vcd.clone());
    let outcome = classify(&bmc, prove.as_ref(), Some(&cover));
    let tail = prove
        .as_ref()
        .map(|p| p.log_tail.clone())
        .unwrap_or(bmc.log_tail);
    Ok((outcome, vcd, cover.cover_hits, tail))
}

#[allow(clippy::too_many_arguments)]
fn check_single_full_cone_cover(
    sby_bin: &Path,
    solver: &SelectedSolver,
    base_json: &Value,
    nl: &Netlist,
    setup: &SetupResult,
    obl: &FormalObligation,
    opts: &FormalRunOptions,
    deadline: Instant,
) -> (SbyStatus, bool, String) {
    if Instant::now() >= deadline {
        return (
            SbyStatus::Timeout,
            false,
            "global formal time budget exhausted".into(),
        );
    }
    let bmc_depth = match derived_bmc_depth(opts, obl.depth_hint) {
        Ok(d) => d,
        Err(e) => return (SbyStatus::Error, false, e),
    };
    let probes = obligation_probes(&obl.spec);
    let Ok((exact_json, _, exact_active)) =
        build_probed_netlist_json_mode(base_json, nl, setup, &probes, CutMode::Full)
    else {
        return (
            SbyStatus::Error,
            false,
            "failed to build full-cone JSON".into(),
        );
    };
    let (_, harness_text) = build_obligation_harness_for_cone(
        nl,
        setup,
        obl,
        Some(&exact_active),
        opts.min_reset_edges,
        opts.common_reset,
    );
    let Ok(tmp) = tempfile::Builder::new().prefix("cdc-verify-cov-").tempdir() else {
        return (SbyStatus::Error, false, "tempdir error".into());
    };
    let w = tmp.path();
    if let Err(err) = write_sby_work_files(
        w,
        &exact_json,
        &harness_text,
        "task.sby",
        &render_sby_file(solver.name, bmc_depth, 8, false),
    ) {
        return (SbyStatus::Error, false, err);
    }
    let per_to = Duration::from_secs(opts.timeout_sec.max(5));
    let mut cov = run_cover_without_dump(sby_bin, w, solver, bmc_depth, per_to, deadline, false);
    if cov.status == SbyStatus::Error
        && cov.log_tail.contains("Found logic loop")
        && probed_json_has_small_async_read_ram(&exact_json)
    {
        cov = run_cover_without_dump(sby_bin, w, solver, bmc_depth, per_to, deadline, true);
    }
    let hit = matches!(cov.status, SbyStatus::Pass | SbyStatus::Fail) && cov.cover_hits > 0;
    (cov.status, hit, cov.log_tail)
}

type CoverCheckRow = (usize, SbyStatus, bool, String);

fn partition_equal_depth_cover_batches(
    obligations: &[FormalObligation],
    freps: &[usize],
    opts: &FormalRunOptions,
) -> (Vec<(usize, Vec<usize>)>, Vec<CoverCheckRow>) {
    let mut by_depth: IndexMap<usize, Vec<usize>> = IndexMap::new();
    let mut err_rows = Vec::new();
    for &frep in freps {
        match derived_bmc_depth(opts, obligations[frep].depth_hint) {
            Ok(d) => by_depth.entry(d).or_default().push(frep),
            Err(e) => err_rows.push((frep, SbyStatus::Error, false, e)),
        }
    }
    let workers = opts.max_workers.clamp(1, 3);
    let mut batches = Vec::new();
    for (depth, group) in by_depth {
        let chunk_sz = group.len().div_ceil(workers).max(1);
        for chunk in group.chunks(chunk_sz) {
            batches.push((depth, chunk.to_vec()));
        }
    }
    (batches, err_rows)
}

#[allow(clippy::too_many_arguments)]
fn check_cover_batch(
    sby_bin: &Path,
    solver: &SelectedSolver,
    base_json: &Value,
    nl: &Netlist,
    setup: &SetupResult,
    obligations: &[FormalObligation],
    bmc_depth: usize,
    chunk: &[usize],
    batch_to: Duration,
    opts: &FormalRunOptions,
    deadline: Instant,
) -> Vec<CoverCheckRow> {
    if Instant::now() >= deadline {
        return chunk
            .iter()
            .map(|&frep| {
                (
                    frep,
                    SbyStatus::Timeout,
                    false,
                    "global formal time budget exhausted".to_string(),
                )
            })
            .collect();
    }
    if chunk.len() == 1 {
        let frep = chunk[0];
        let (st, hit, tail) = check_single_full_cone_cover(
            sby_bin,
            solver,
            base_json,
            nl,
            setup,
            &obligations[frep],
            opts,
            deadline,
        );
        return vec![(frep, st, hit, tail)];
    }

    let sub_chunk: Vec<&FormalObligation> = chunk.iter().map(|&i| &obligations[i]).collect();
    let batch_cov = (|| -> Option<SbyRun> {
        let (batched_json, batched_sv) = build_batched_observer_cover_harness(
            base_json,
            nl,
            setup,
            &sub_chunk,
            opts.min_reset_edges,
            opts.common_reset,
        )
        .ok()??;
        let tmp = tempfile::Builder::new()
            .prefix("cdc-verify-batchcov-")
            .tempdir()
            .ok()?;
        let w = tmp.path();
        write_sby_work_files(
            w,
            &batched_json,
            &batched_sv,
            "task.sby",
            &render_sby_file(solver.name, bmc_depth, 8, false),
        )
        .ok()?;
        let mut r = run_cover_without_dump(sby_bin, w, solver, bmc_depth, batch_to, deadline, false);
        if r.status == SbyStatus::Error
            && r.log_tail.contains("Found logic loop")
            && probed_json_has_small_async_read_ram(&batched_json)
        {
            r = run_cover_without_dump(sby_bin, w, solver, bmc_depth, batch_to, deadline, true);
        }
        Some(r)
    })();

    let mut chunk_rows: Vec<CoverCheckRow> = match batch_cov {
        Some(cov) => chunk
            .iter()
            .enumerate()
            .map(|(j, &frep)| {
                let label = format!("cdc_cov_{j}");
                let has_lbl = cov.reached_labels.contains(&label);
                match cov.status {
                    SbyStatus::Pass if has_lbl => {
                        (frep, SbyStatus::Pass, true, cov.log_tail.clone())
                    }
                    SbyStatus::Pass => (
                        frep,
                        SbyStatus::Error,
                        false,
                        format!(
                            "cover solver reported PASSED without expected label `{label}`\n{}",
                            cov.log_tail
                        ),
                    ),
                    SbyStatus::Fail if has_lbl => {
                        (frep, SbyStatus::Pass, true, cov.log_tail.clone())
                    }
                    SbyStatus::Fail => (frep, SbyStatus::Fail, false, cov.log_tail.clone()),
                    SbyStatus::Timeout if has_lbl => {
                        (frep, SbyStatus::Pass, true, cov.log_tail.clone())
                    }
                    other => (frep, other, false, cov.log_tail.clone()),
                }
            })
            .collect(),
        None => chunk
            .iter()
            .map(|&frep| (frep, SbyStatus::Unknown, false, String::new()))
            .collect(),
    };

    for row in &mut chunk_rows {
        if !row.2 {
            if Instant::now() < deadline {
                let (st, hit, tail) = check_single_full_cone_cover(
                    sby_bin,
                    solver,
                    base_json,
                    nl,
                    setup,
                    &obligations[row.0],
                    opts,
                    deadline,
                );
                *row = (row.0, st, hit, tail);
            } else if row.1 == SbyStatus::Unknown && row.3.is_empty() {
                *row = (
                    row.0,
                    SbyStatus::Timeout,
                    false,
                    "global formal time budget exhausted".into(),
                );
            }
        }
    }
    chunk_rows
}

/// Check full-cone non-vacuity for every distinct `full_member_rep` subgroup in `freps`.
#[allow(clippy::too_many_arguments)]
fn check_batched_full_cone_covers(
    sby_bin: &Path,
    solver: &SelectedSolver,
    base_json: &Value,
    nl: &Netlist,
    setup: &SetupResult,
    obligations: &[FormalObligation],
    freps: &[usize],
    opts: &FormalRunOptions,
    deadline: Instant,
) -> Vec<CoverCheckRow> {
    if freps.is_empty() {
        return Vec::new();
    }

    let (batches, mut collected) = partition_equal_depth_cover_batches(obligations, freps, opts);
    if !batches.is_empty() {
        let has_multi = batches.iter().any(|(_, c)| c.len() > 1);
        let batch_to = if has_multi {
            let Some(batch_secs) = opts.timeout_sec.checked_mul(6) else {
                for (_, chunk) in batches {
                    for frep in chunk {
                        collected.push((
                            frep,
                            SbyStatus::Error,
                            false,
                            format!(
                                "formal batch timeout overflow for timeout_sec={}",
                                opts.timeout_sec
                            ),
                        ));
                    }
                }
                let mut by_frep: HashMap<usize, CoverCheckRow> =
                    collected.into_iter().map(|r| (r.0, r)).collect();
                return freps.iter().filter_map(|f| by_frep.remove(f)).collect();
            };
            Duration::from_secs(batch_secs.max(30))
        } else {
            Duration::from_secs(opts.timeout_sec.max(5))
        };

        let workers = opts.max_workers.clamp(1, 3).min(batches.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let batch_rows: Vec<CoverCheckRow> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    let next_ref = &next_idx;
                    let batches_ref = &batches;
                    scope.spawn(move || -> Vec<CoverCheckRow> {
                        enforce_cpu_cap(3);
                        let mut local = Vec::new();
                        loop {
                            let idx = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= batches_ref.len() {
                                break;
                            }
                            let (bmc_depth, ref chunk) = batches_ref[idx];
                            local.extend(check_cover_batch(
                                sby_bin,
                                solver,
                                base_json,
                                nl,
                                setup,
                                obligations,
                                bmc_depth,
                                chunk,
                                batch_to,
                                opts,
                                deadline,
                            ));
                        }
                        local
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        collected.extend(batch_rows);
    }

    let mut by_frep: HashMap<usize, CoverCheckRow> =
        collected.into_iter().map(|r| (r.0, r)).collect();
    freps.iter().filter_map(|f| by_frep.remove(f)).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SolveStrategy {
    /// Multi-subgroup class representative: try `CutMode` and verify full-cone reachability per subgroup.
    SharedCut(CutMode),
    /// Single-subgroup obligation: allow auto-cut (>120 FF) with inline exact cover, else full cone.
    AutoFull,
    /// Unreached Gray subgroup whose sound cutpoint over-approximation already passed BMC
    /// and whose full-cone cover returned 0 hits: prove unbounded safety on the exact model via `abc pdr`.
    QuiescentGrayPdr,
    /// Full-cone fallback without redundant cutpoint retry.
    ExactFullOnly,
}

struct BatchSolver<'a> {
    sby_bin: PathBuf,
    primary_solver: SelectedSolver,
    fallback_solver: Option<SelectedSolver>,
    base_json: Value,
    nl: &'a Netlist,
    setup: &'a SetupResult,
    obligations: &'a [FormalObligation],
    opts: &'a FormalRunOptions,
    keep_dir: Option<PathBuf>,
    lazy_witness_dir: Mutex<Option<PathBuf>>,
    deadline: Instant,
}

impl BatchSolver<'_> {
    fn persist_counterexample_vcd(
        &self,
        obl: &FormalObligation,
        vcd_opt: Option<PathBuf>,
    ) -> Result<String, String> {
        let src_vcd = vcd_opt
            .filter(|p| vcd_has_timestamps(p))
            .ok_or_else(|| "missing or empty counterexample VCD".to_string())?;
        let vcd_out_dir = match self.keep_dir {
            Some(ref d) => d.clone(),
            None => {
                let mut guard = self.lazy_witness_dir.lock().unwrap();
                match *guard {
                    Some(ref d) => d.clone(),
                    None => {
                        let d = allocate_witness_dir("formal")
                            .map_err(|e| format!("failed to allocate witness directory: {e}"))?;
                        *guard = Some(d.clone());
                        d
                    }
                }
            }
        };
        let dst = vcd_out_dir.join(format!(
            "{}__{}.vcd",
            sanitize_id(&self.nl.top_module),
            sanitize_id(&obl.id)
        ));
        fs::create_dir_all(&vcd_out_dir)
            .and_then(|()| {
                if src_vcd == dst {
                    Ok(())
                } else {
                    fs::copy(&src_vcd, &dst).map(|_| ())
                }
            })
            .map_err(|e| format!("failed to persist counterexample VCD: {e}"))?;
        Ok(dst.display().to_string())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_cut_attempt(
        &self,
        obl: &FormalObligation,
        cmode: CutMode,
        probes: &[super::harness::HarnessProbe],
        work_base: &Path,
        exact_json: &Value,
        harness_text: &str,
        bmc_depth: usize,
        strategy: SolveStrategy,
        start: Instant,
    ) -> Option<(FormalResult, bool)> {
        let (abs_json, abs_flops, abs_active) =
            build_probed_netlist_json_mode(&self.base_json, self.nl, self.setup, probes, cmode)
                .ok()?;
        let (_, abs_harness) = build_obligation_harness_for_cone(
            self.nl,
            self.setup,
            obl,
            Some(&abs_active),
            self.opts.min_reset_edges,
            self.opts.common_reset,
        );
        let abs_prove = abs_flops <= 32
            && !matches!(
                obl.kind,
                ObligationKind::Fifo | ObligationKind::Reconvergence | ObligationKind::Pulse
            );
        let (out, _, abs_cov, abs_tail) = run_single_attempt(
            &self.sby_bin,
            &work_base.join("abs"),
            &abs_json,
            &abs_harness,
            &self.primary_solver,
            bmc_depth,
            abs_prove,
            false,
            self.opts.timeout_sec,
            self.deadline,
        )
        .ok()?;
        if !out.is_pass() || abs_cov == 0 {
            return None;
        }
        let cut_engine = format!("smtbmc/{}(cut)", self.primary_solver.name);
        if matches!(strategy, SolveStrategy::SharedCut(_)) {
            return Some((
                mk_result(
                    obl,
                    out,
                    cut_engine,
                    start.elapsed().as_millis() as u64,
                    None,
                    0,
                    abs_tail,
                ),
                true,
            ));
        }
        let cov_dir = work_base.join("exact_cov");
        write_sby_work_files(
            &cov_dir,
            exact_json,
            harness_text,
            "task.sby",
            &render_sby_file(self.primary_solver.name, bmc_depth, 8, false),
        )
        .ok()?;
        let mut fc = run_cover_without_dump(
            &self.sby_bin,
            &cov_dir,
            &self.primary_solver,
            bmc_depth,
            Duration::from_secs(self.opts.timeout_sec.max(5)),
            self.deadline,
            false,
        );
        if fc.status == SbyStatus::Error
            && fc.log_tail.contains("Found logic loop")
            && probed_json_has_small_async_read_ram(exact_json)
        {
            fc = run_cover_without_dump(
                &self.sby_bin,
                &cov_dir,
                &self.primary_solver,
                bmc_depth,
                Duration::from_secs(self.opts.timeout_sec.max(5)),
                self.deadline,
                true,
            );
        }
        if matches!(fc.status, SbyStatus::Pass | SbyStatus::Fail) && fc.cover_hits > 0 {
            return Some((
                mk_result(
                    obl,
                    out,
                    cut_engine,
                    start.elapsed().as_millis() as u64,
                    None,
                    fc.cover_hits,
                    abs_tail,
                ),
                false,
            ));
        }
        None
    }

    fn solve_one(&self, obl: &FormalObligation, strategy: SolveStrategy) -> (FormalResult, bool) {
        let Self {
            ref sby_bin,
            ref primary_solver,
            ref fallback_solver,
            ref base_json,
            nl,
            setup,
            opts,
            ref keep_dir,
            deadline,
            ..
        } = *self;
        let keep_dir = keep_dir.as_deref();
        let start = Instant::now();
        if matches!(
            obl.spec,
            super::ObligationSpec::Fifo {
                max_occupancy: None,
                ..
            }
        ) {
            return (
                mk_result(
                    obl,
                    FormalOutcome::Unknown,
                    primary_solver.name,
                    0,
                    None,
                    0,
                    "unsupported FIFO storage geometry: unable to verify backing storage capacity",
                ),
                false,
            );
        }
        if start >= deadline {
            return (
                mk_result(
                    obl,
                    FormalOutcome::Timeout,
                    format!("smtbmc/{}", primary_solver.name),
                    0,
                    None,
                    0,
                    "global formal time budget exhausted",
                ),
                false,
            );
        }
        let bmc_depth = match derived_bmc_depth(opts, obl.depth_hint) {
            Ok(d) => d,
            Err(e) => {
                return (
                    mk_result(
                        obl,
                        FormalOutcome::ToolError,
                        primary_solver.name,
                        start.elapsed().as_millis() as u64,
                        None,
                        0,
                        e,
                    ),
                    false,
                );
            }
        };
        let probes = obligation_probes(&obl.spec);

        let (exact_json, kept_flops, exact_active) =
            match build_probed_netlist_json_mode(base_json, nl, setup, &probes, CutMode::Full) {
                Ok(v) => v,
                Err(e) => {
                    return (
                        mk_result(
                            obl,
                            FormalOutcome::ToolError,
                            primary_solver.name,
                            start.elapsed().as_millis() as u64,
                            None,
                            0,
                            e,
                        ),
                        false,
                    );
                }
            };
        let (_, harness_text) = build_obligation_harness_for_cone(
            nl,
            setup,
            obl,
            Some(&exact_active),
            opts.min_reset_edges,
            opts.common_reset,
        );

        let mut tmp_guard: Option<tempfile::TempDir> = None;
        let work_base = match keep_dir {
            Some(dir) => dir.join(sanitize_id(&obl.id)),
            None => match tempfile::Builder::new()
                .prefix("cdc-verify-formal-")
                .tempdir()
            {
                Ok(t) => tmp_guard.insert(t).path().to_path_buf(),
                Err(e) => {
                    return (
                        mk_result(
                            obl,
                            FormalOutcome::ToolError,
                            primary_solver.name,
                            0,
                            None,
                            0,
                            format!("tempdir error: {e}"),
                        ),
                        false,
                    );
                }
            },
        };

        let effective_cut = match strategy {
            SolveStrategy::SharedCut(cm) => Some(cm),
            SolveStrategy::AutoFull if kept_flops > 120 => Some(default_cut_mode(&obl.spec)),
            _ => None,
        };

        if let Some(cmode) = effective_cut {
            if let Some(cut_res) = self.try_cut_attempt(
                obl,
                cmode,
                &probes,
                &work_base,
                &exact_json,
                &harness_text,
                bmc_depth,
                strategy,
                start,
            ) {
                return cut_res;
            }
        }

        let try_prove = kept_flops <= 48
            && !matches!(
                obl.kind,
                ObligationKind::Fifo | ObligationKind::Reconvergence | ObligationKind::Pulse
            );
        let allow_quiescent_pdr = obl.kind == ObligationKind::Gray;

        let run_solver = |solver: &SelectedSolver, dir: &Path| {
            if strategy == SolveStrategy::QuiescentGrayPdr {
                run_quiescent_gray_pdr(
                    sby_bin,
                    dir,
                    &exact_json,
                    &harness_text,
                    solver,
                    bmc_depth,
                    opts.timeout_sec,
                    deadline,
                    false,
                )
            } else {
                run_single_attempt(
                    sby_bin,
                    dir,
                    &exact_json,
                    &harness_text,
                    solver,
                    bmc_depth,
                    try_prove,
                    allow_quiescent_pdr,
                    opts.timeout_sec,
                    deadline,
                )
            }
        };
        let mut engine_label = format!("smtbmc/{}", primary_solver.name);
        let mut attempt = run_solver(primary_solver, &work_base.join("exact"));
        if matches!(attempt, Ok((FormalOutcome::ToolError, _, _, _))) {
            if let Some(ref fb) = fallback_solver {
                engine_label = format!("smtbmc/{}->{}", primary_solver.name, fb.name);
                attempt = run_solver(fb, &work_base.join("exact_z3"));
            }
        }

        let res = match attempt {
            Ok((mut outcome, vcd_opt, cov, mut tail)) => {
                if outcome == FormalOutcome::Proven && cov == 0 {
                    engine_label = "abc/pdr(quiescent-gray)".into();
                }
                let mut saved_vcd = None;
                if outcome == FormalOutcome::Counterexample {
                    match self.persist_counterexample_vcd(obl, vcd_opt) {
                        Ok(path) => saved_vcd = Some(path),
                        Err(e) => {
                            outcome = FormalOutcome::ToolError;
                            tail = format!("{e}\n{tail}");
                        }
                    }
                }
                mk_result(
                    obl,
                    outcome,
                    engine_label,
                    start.elapsed().as_millis() as u64,
                    saved_vcd,
                    cov,
                    tail,
                )
            }
            Err(e) => mk_result(
                obl,
                FormalOutcome::ToolError,
                engine_label,
                start.elapsed().as_millis() as u64,
                None,
                0,
                e,
            ),
        };
        (res, false)
    }

    fn run_batch(
        &self,
        tasks: &[(usize, SolveStrategy)],
        dst: &mut IndexMap<usize, FormalResult>,
        verified_cuts: &mut BTreeSet<usize>,
    ) -> usize {
        if tasks.is_empty() {
            return 0;
        }
        let workers = self.opts.max_workers.clamp(1, 3).min(tasks.len());
        let queue: Mutex<VecDeque<(usize, SolveStrategy)>> =
            Mutex::new(tasks.iter().copied().collect());
        let results: Mutex<Vec<(usize, FormalResult, bool)>> =
            Mutex::new(Vec::with_capacity(tasks.len()));
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    enforce_cpu_cap(3);
                    loop {
                        let job = queue.lock().unwrap().pop_front();
                        let Some((idx, strat)) = job else {
                            break;
                        };
                        let (res, cut_ok) = self.solve_one(&self.obligations[idx], strat);
                        results.lock().unwrap().push((idx, res, cut_ok));
                    }
                });
            }
        });
        let mut vec = results.into_inner().unwrap();
        vec.sort_by_key(|(idx, _, _)| *idx);
        let ran = vec.len();
        for (idx, r, cut_ok) in vec {
            if cut_ok {
                verified_cuts.insert(idx);
            }
            dst.insert(idx, r);
        }
        ran
    }
}

/// Solve representatives with verified cutpoint over-approximation, per-subgroup full-cone
/// cover checking, and exact full-cone refinement (`<= 3` workers).
/// Returns `(solved_by_full_rep, sby_runs_executed)`.
pub fn solve_representatives(
    nl: &Netlist,
    setup: &SetupResult,
    obligations: &[FormalObligation],
    eq_plan: &EquivPlan,
    opts: &FormalRunOptions,
    deadline: Instant,
) -> (IndexMap<usize, FormalResult>, usize) {
    enforce_cpu_cap(3);
    let mut out = IndexMap::with_capacity(eq_plan.representative_indices.len());
    let mut cut_verified = BTreeSet::new();
    let fail_all = |engine: &str, msg: String| -> (IndexMap<usize, FormalResult>, usize) {
        let mut errs = IndexMap::with_capacity(eq_plan.representative_indices.len());
        for idx in 0..obligations.len() {
            let frep = eq_plan.full_member_rep[idx];
            if !errs.contains_key(&frep) {
                errs.insert(
                    frep,
                    mk_result(
                        &obligations[frep],
                        FormalOutcome::ToolError,
                        engine,
                        0,
                        None,
                        0,
                        &msg,
                    ),
                );
            }
        }
        (errs, 0)
    };
    let Some(sby_bin) = resolve_binary("sby") else {
        return fail_all(
            "none",
            "sby binary not found in PATH or oss-cad-suite".into(),
        );
    };

    let bw_bin = resolve_binary("bitwuzla");
    let z3_bin = resolve_binary("z3");
    let (primary_solver, fallback_solver) = match opts.solver {
        FormalSolver::Bitwuzla if bw_bin.is_some() => (
            SelectedSolver {
                name: "bitwuzla",
                bin: bw_bin,
            },
            z3_bin.map(|bin| SelectedSolver {
                name: "z3",
                bin: Some(bin),
            }),
        ),
        FormalSolver::Bitwuzla if z3_bin.is_some() => (
            SelectedSolver {
                name: "z3",
                bin: z3_bin,
            },
            None,
        ),
        FormalSolver::Z3 if z3_bin.is_some() => (
            SelectedSolver {
                name: "z3",
                bin: z3_bin,
            },
            None,
        ),
        FormalSolver::Z3 if bw_bin.is_some() => (
            SelectedSolver {
                name: "bitwuzla",
                bin: bw_bin,
            },
            None,
        ),
        _ => (
            SelectedSolver {
                name: "bitwuzla",
                bin: None,
            },
            None,
        ),
    };

    let base_json: Value = match serde_json::from_str(&nl.raw_yosys_json) {
        Ok(v) => v,
        Err(e) => {
            return fail_all(
                primary_solver.name,
                format!("failed to parse base Yosys JSON: {e}"),
            );
        }
    };

    // Persist counterexample VCDs in `--keep-work` or a lazily created (`O_EXCL`)
    // per-run witness directory so passing runs leave zero empty directories on disk.
    let keep_dir: Option<PathBuf> = match opts.keep_work_dir.as_ref() {
        Some(dir) => match fs::create_dir_all(dir).and_then(|()| fs::canonicalize(dir)) {
            Ok(abs) => Some(abs),
            Err(e) => {
                return fail_all(
                    primary_solver.name,
                    format!("failed to prepare keep-work directory: {e}"),
                );
            }
        },
        None => None,
    };

    let batch = BatchSolver {
        sby_bin,
        primary_solver,
        fallback_solver,
        base_json,
        nl,
        setup,
        obligations,
        opts,
        keep_dir,
        lazy_witness_dir: Mutex::new(None),
        deadline,
    };
    let mut sby_runs = 0usize;

    let mut freps_by_rep: IndexMap<usize, Vec<usize>> = IndexMap::new();
    let mut seen_rep_frep: HashSet<(usize, usize)> = HashSet::new();
    for m in 0..obligations.len() {
        let rep_idx = eq_plan.member_rep[m];
        let frep = eq_plan.full_member_rep[m];
        if seen_rep_frep.insert((rep_idx, frep)) {
            freps_by_rep.entry(rep_idx).or_default().push(frep);
        }
    }

    let initial_reps: Vec<(usize, SolveStrategy)> = eq_plan
        .representative_indices
        .iter()
        .map(|&rep_idx| {
            let strat = if freps_by_rep.get(&rep_idx).is_some_and(|v| v.len() > 1) {
                SolveStrategy::SharedCut(default_cut_mode(&obligations[rep_idx].spec))
            } else {
                SolveStrategy::AutoFull
            };
            (rep_idx, strat)
        })
        .collect();
    sby_runs += batch.run_batch(&initial_reps, &mut out, &mut cut_verified);

    // No shared cutpoint pass is inherited without full-cone reachability: unreached non-Gray
    // subgroups become `Unknown`, and unreached Gray subgroups require unbounded `abc pdr`.
    let mut quiescent_gray_freps: HashSet<usize> = HashSet::new();
    let verified_list: Vec<usize> = cut_verified.iter().copied().collect();
    let mut rep_map: IndexMap<usize, FormalResult> = IndexMap::new();
    let mut frep_owner: IndexMap<usize, usize> = IndexMap::new();
    for rep_idx in verified_list {
        let Some(rep_res) = out.swap_remove(&rep_idx) else {
            continue;
        };
        if let Some(freps) = freps_by_rep.get(&rep_idx) {
            for &frep in freps {
                frep_owner.entry(frep).or_insert(rep_idx);
            }
        }
        rep_map.insert(rep_idx, rep_res);
    }
    if !frep_owner.is_empty() {
        let all_freps: Vec<usize> = frep_owner.keys().copied().collect();
        if Instant::now() >= deadline {
            for (&frep, &rep_idx) in &frep_owner {
                let rep_res = &rep_map[&rep_idx];
                out.insert(
                    frep,
                    mk_result(
                        &obligations[frep],
                        FormalOutcome::Timeout,
                        rep_res.engine.clone(),
                        0,
                        None,
                        0,
                        "global formal time budget exhausted",
                    ),
                );
            }
        } else {
            let cov_start = Instant::now();
            let cov_results = check_batched_full_cone_covers(
                &batch.sby_bin,
                &batch.primary_solver,
                &batch.base_json,
                nl,
                setup,
                obligations,
                &all_freps,
                opts,
                deadline,
            );
            let cov_ms = cov_start.elapsed().as_millis() as u64;
            let mut credited_rep: HashSet<usize> = HashSet::new();
            for (idx_in_batch, (frep, st, hit, tail)) in cov_results.into_iter().enumerate() {
                let rep_idx = frep_owner[&frep];
                let rep_res = &rep_map[&rep_idx];
                let fobl = &obligations[frep];
                let mut elapsed = if credited_rep.insert(rep_idx) {
                    rep_res.elapsed_ms
                } else {
                    0
                };
                if idx_in_batch == 0 {
                    elapsed += cov_ms;
                }
                if hit {
                    let engine = if frep == rep_idx {
                        rep_res.engine.clone()
                    } else {
                        format!("{}(cut+cov)", rep_res.engine)
                    };
                    out.insert(
                        frep,
                        mk_result(fobl, rep_res.outcome, engine, elapsed, None, 1, tail),
                    );
                } else if st == SbyStatus::Timeout {
                    out.insert(
                        frep,
                        mk_result(
                            fobl,
                            FormalOutcome::Timeout,
                            rep_res.engine.clone(),
                            elapsed,
                            None,
                            0,
                            tail,
                        ),
                    );
                } else if st == SbyStatus::Error {
                    out.insert(
                        frep,
                        mk_result(
                            fobl,
                            FormalOutcome::ToolError,
                            rep_res.engine.clone(),
                            elapsed,
                            None,
                            0,
                            tail,
                        ),
                    );
                } else if fobl.kind != ObligationKind::Gray {
                    let msg = if tail.is_empty() {
                        "full-cone cover unreached (vacuous)".to_string()
                    } else {
                        tail
                    };
                    out.insert(
                        frep,
                        mk_result(
                            fobl,
                            FormalOutcome::Unknown,
                            format!("{}(vacuous-full)", rep_res.engine),
                            elapsed,
                            None,
                            0,
                            msg,
                        ),
                    );
                } else if st == SbyStatus::Fail {
                    quiescent_gray_freps.insert(frep);
                }
            }
        }
    }

    let mut fallback_reps: Vec<(usize, SolveStrategy)> = Vec::new();
    let mut seen_fallback: HashSet<usize> = HashSet::new();
    for &frep in &eq_plan.full_member_rep {
        if !out.contains_key(&frep) && seen_fallback.insert(frep) {
            let strat = if quiescent_gray_freps.contains(&frep) {
                SolveStrategy::QuiescentGrayPdr
            } else {
                SolveStrategy::ExactFullOnly
            };
            fallback_reps.push((frep, strat));
        }
    }
    let mut dummy_cuts = BTreeSet::new();
    sby_runs += batch.run_batch(&fallback_reps, &mut out, &mut dummy_cuts);

    (out, sby_runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_log_classifies_sby_status_and_cover_labels() {
        let d = Path::new("/nonexistent");
        for (log, timed_out, expected) in [
            ("SBY 1 [t] DONE (FAIL, rc=2)\n", false, SbyStatus::Fail),
            ("x\nSBY [t] DONE (PASS, rc=0)\n", false, SbyStatus::Pass),
            ("SBY [t] DONE (UNKNOWN, rc=4)\n", false, SbyStatus::Unknown),
            ("SBY [t] DONE (TIMEOUT, rc=8)\n", false, SbyStatus::Timeout),
            ("SBY [t] DONE (ERROR, rc=16)\n", false, SbyStatus::Error),
            ("SBY [t] DONE (UNKNOWN, rc=16)\n", false, SbyStatus::Error),
            ("SBY [t] DONE (PASS, rc=1)\n", false, SbyStatus::Error),
            ("no status here", false, SbyStatus::Error),
            ("DONE (PASS, rc=0)", true, SbyStatus::Timeout),
        ] {
            assert_eq!(parse_log(log, d, timed_out).status, expected, "{log:?}");
        }
        let c = parse_log(
            "Reached cover statement in step 5 at top: harness.sv:12.4-12.30 (cdc_cov_2)\nDONE (PASS, rc=0)",
            d,
            false,
        );
        assert_eq!(c.cover_hits, 1);
        assert!(c.reached_labels.contains("cdc_cov_2"));
    }

    #[test]
    fn run_sby_task_rejects_exit_code_disagreement_across_all_banners() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        for (idx, (banner, rc, expected)) in [
            ("DONE (PASS, rc=0)", 0, SbyStatus::Pass),
            ("DONE (FAIL, rc=2)", 2, SbyStatus::Fail),
            ("DONE (UNKNOWN, rc=4)", 4, SbyStatus::Unknown),
            ("DONE (TIMEOUT, rc=8)", 8, SbyStatus::Timeout),
            ("DONE (UNKNOWN, rc=4)", 16, SbyStatus::Error),
            ("DONE (FAIL, rc=2)", 1, SbyStatus::Error),
            ("DONE (TIMEOUT, rc=8)", 1, SbyStatus::Error),
        ]
        .into_iter()
        .enumerate()
        {
            let script = tmp.path().join(format!("fake_sby_{idx}.sh"));
            fs::write(
                &script,
                format!("#!/usr/bin/env bash\necho '{banner}'\nexit {rc}\n"),
            )
            .unwrap();
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();

            let run = run_sby_task(
                &script,
                None,
                tmp.path(),
                "task.sby",
                "prove",
                Duration::from_secs(5),
            );
            assert_eq!(
                run.status, expected,
                "banner={banner:?} exit_code={rc} should map to {expected:?}"
            );
        }
    }

    #[test]
    fn parse_smtbmc_cover_log_enforces_exit_code_and_banner() {
        for (log, rc, timed_out, expected, want_lbl) in [
            (
                "##   0:00:00  Reached cover statement in step 1 at h: harness.sv:8.5-8.32 (\\cdc_cov_0)\n##   0:00:00  Status: PASSED\n",
                0,
                false,
                SbyStatus::Pass,
                Some("cdc_cov_0"),
            ),
            (
                "##   0:00:00  Reached cover statement in step 1 at h: cdc_cov_0\n##   0:00:00  Status: FAILED\n",
                1,
                false,
                SbyStatus::Fail,
                Some("cdc_cov_0"),
            ),
            ("##   0:00:00  Status: PASSED\n", 2, false, SbyStatus::Error, None),
            ("##   0:00:00  Status: PASSED\n", 0, true, SbyStatus::Timeout, None),
        ] {
            let parsed = parse_smtbmc_cover_log(log, rc, timed_out);
            assert_eq!(parsed.status, expected);
            if let Some(lbl) = want_lbl {
                assert!(parsed.reached_labels.contains(lbl));
            }
        }
    }

    #[test]
    fn vacuous_pass_is_unknown_and_induction_gap_is_bounded() {
        let ok = parse_log("DONE (PASS, rc=0)", Path::new("."), false);
        let none = parse_log("DONE (FAIL, rc=2)", Path::new("."), false);
        let hit = parse_log(
            "Reached cover statement in step 1 at h: c0\nDONE (PASS, rc=0)",
            Path::new("."),
            false,
        );
        let unk = parse_log("DONE (UNKNOWN, rc=4)", Path::new("."), false);
        let err = parse_log("DONE (ERROR, rc=16)", Path::new("."), false);
        let to = parse_log("", Path::new("."), true);
        assert_eq!(classify(&ok, None, None), FormalOutcome::Unknown);
        assert_eq!(classify(&ok, Some(&ok), None), FormalOutcome::Unknown);
        assert_eq!(classify(&ok, None, Some(&none)), FormalOutcome::Unknown);
        assert_eq!(
            classify(&ok, Some(&unk), Some(&hit)),
            FormalOutcome::BoundedPass
        );
        assert_eq!(
            classify(&ok, Some(&err), Some(&hit)),
            FormalOutcome::ToolError
        );
        assert_eq!(classify(&ok, Some(&to), Some(&hit)), FormalOutcome::Timeout);
        assert_eq!(classify(&ok, Some(&ok), Some(&hit)), FormalOutcome::Proven);
        assert_eq!(classify(&none, None, None), FormalOutcome::Counterexample);
    }

    #[test]
    fn run_sby_task_retains_cover_and_trace_evidence_across_middle_log_truncation() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let trace_rel = "task_bmc/engine_0/trace.vcd";
        let trace_abs = tmp.path().join(trace_rel);
        fs::create_dir_all(trace_abs.parent().unwrap()).unwrap();
        fs::write(
            &trace_abs,
            "$var wire 1 ! clk $end\n$enddefinitions $end\n#0\n0!\n",
        )
        .unwrap();

        let fake_sby = tmp.path().join("fake_sby_trunc.py");
        fs::write(
            &fake_sby,
            r#"#!/usr/bin/env python3
import sys
task = sys.argv[-1]
pad_head = (b"H" * 1023 + b"\n") * 8700
pad_tail = (b"T" * 1023 + b"\n") * 4600
out = sys.stdout.buffer
out.write(pad_head)
if task == "cover":
    out.write(b"SBY 00:00:01 [task_cover] engine_0: ##   0:00:00  Reached cover statement in step 3 at cdc_formal_harness: harness.sv:10.5-10.30 (\\cdc_cov_mid)\n")
    out.write(pad_tail)
    out.write(b"SBY 00:00:02 [task_cover] DONE (PASS, rc=0)\n")
    out.flush()
    sys.exit(0)
else:
    out.write(b"SBY 00:00:01 [task_bmc] summary: counterexample trace [task_bmc]: task_bmc/engine_0/trace.vcd\n")
    out.write(pad_tail)
    out.write(b"SBY 00:00:02 [task_bmc] DONE (FAIL, rc=2)\n")
    out.flush()
    sys.exit(2)
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_sby).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_sby, perms).unwrap();

        let cov_run = run_sby_task(
            &fake_sby,
            None,
            tmp.path(),
            "task.sby",
            "cover",
            Duration::from_secs(10),
        );
        assert_eq!(cov_run.status, SbyStatus::Pass);
        assert_eq!(cov_run.cover_hits, 1);
        assert!(cov_run.reached_labels.contains("cdc_cov_mid"));

        let ok_bmc = parse_log("DONE (PASS, rc=0)", tmp.path(), false);
        assert_eq!(
            classify(&ok_bmc, Some(&ok_bmc), Some(&cov_run)),
            FormalOutcome::Proven
        );

        let cex_run = run_sby_task(
            &fake_sby,
            None,
            tmp.path(),
            "task.sby",
            "bmc",
            Duration::from_secs(10),
        );
        assert_eq!(cex_run.status, SbyStatus::Fail);
        assert_eq!(cex_run.vcd.as_deref(), Some(trace_abs.as_path()));
    }

    #[test]
    fn child_path_env_and_run_sby_task_expose_separate_solver_directory() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let sby_dir = tmp.path().join("sby_dir");
        let solver_dir = tmp.path().join("solver_dir");
        fs::create_dir_all(&sby_dir).unwrap();
        fs::create_dir_all(&solver_dir).unwrap();

        let fake_solver = solver_dir.join("custom_solver_probe");
        fs::write(&fake_solver, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        fs::set_permissions(&fake_solver, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_sby = sby_dir.join("sby");
        fs::write(
            &fake_sby,
            "#!/usr/bin/env bash\ncommand -v custom_solver_probe >/dev/null || exit 16\necho 'DONE (PASS, rc=0)'\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&fake_sby, fs::Permissions::from_mode(0o755)).unwrap();

        let env_str = child_path_env(&fake_sby, Some(&fake_solver));
        let path_val = env_str.strip_prefix("PATH=").expect("PATH= prefix");
        let entries: Vec<PathBuf> = std::env::split_paths(path_val).collect();
        assert_eq!(entries[0], sby_dir.canonicalize().unwrap());
        assert_eq!(entries[1], solver_dir.canonicalize().unwrap());

        let without_solver = run_sby_task(
            &fake_sby,
            None,
            tmp.path(),
            "task.sby",
            "bmc",
            Duration::from_secs(5),
        );
        assert_eq!(without_solver.status, SbyStatus::Error);

        let with_solver = run_sby_task(
            &fake_sby,
            Some(&fake_solver),
            tmp.path(),
            "task.sby",
            "bmc",
            Duration::from_secs(5),
        );
        assert_eq!(with_solver.status, SbyStatus::Pass);
    }

    #[test]
    fn expired_prove_deadline_returns_timeout_instead_of_skipping_proof() {
        let expired = Instant::now() - Duration::from_millis(1);
        assert!(matches!(
            run_selected_prove(true, 10, expired, |_| unreachable!()),
            Err(FormalOutcome::Timeout)
        ));
        assert!(matches!(
            run_selected_prove(false, 10, expired, |_| unreachable!()),
            Ok(None)
        ));
    }

    #[test]
    fn derived_bmc_depth_rejects_out_of_range_and_overflow_bounds() {
        let valid = FormalRunOptions {
            bmc_depth: MAX_BMC_DEPTH,
            min_reset_edges: 12,
            ..FormalRunOptions::default()
        };
        assert_eq!(derived_bmc_depth(&valid, 18), Ok(MAX_BMC_DEPTH + 20));
        assert!(derived_bmc_depth(&valid, usize::MAX).is_err());
        assert!(derived_bmc_depth(&valid, usize::MAX / 2 + 1).is_err());

        for bad_depth in [0, MIN_BMC_DEPTH - 1, MAX_BMC_DEPTH + 1, usize::MAX] {
            let bad = FormalRunOptions {
                bmc_depth: bad_depth,
                ..FormalRunOptions::default()
            };
            assert!(derived_bmc_depth(&bad, 18).is_err(), "depth={bad_depth}");
        }
    }

    #[test]
    fn partition_equal_depth_cover_batches_isolates_distinct_bounds() {
        use crate::formal::ObligationSpec;

        let mk_obl = |idx: usize, hint: usize| FormalObligation {
            id: format!("OBL-GRAY:{idx}"),
            kind: ObligationKind::Gray,
            src_domain: "clk_a".into(),
            dst_domain: "clk_b".into(),
            sink: format!("s_{idx}"),
            spec: ObligationSpec::Gray {
                bus_bits: vec![2, 3],
            },
            equiv_key: format!("k_{idx}"),
            full_equiv_key: format!("fk_{idx}"),
            depth_hint: hint,
            src_loc: None,
        };
        let obls = vec![
            mk_obl(0, 12),
            mk_obl(1, 36),
            mk_obl(2, 16),
            mk_obl(3, 36),
            mk_obl(4, usize::MAX),
        ];
        let opts = FormalRunOptions {
            bmc_depth: 16,
            min_reset_edges: 2,
            max_workers: 1,
            ..FormalRunOptions::default()
        };
        let (batches, errs) = partition_equal_depth_cover_batches(&obls, &[0, 1, 2, 3, 4], &opts);
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].0, 4);
        assert_eq!(batches, vec![(16, vec![0, 2]), (36, vec![1, 3])]);
    }

    fn delayed_vs_fast_gray_fixture() -> (Netlist, SetupResult, Value, Vec<FormalObligation>) {
        use crate::formal::obligations::{generate_obligations, ObligationOptions};
        use crate::pipeline::run::{run_lint, LintRequest};
        use crate::setup::sdc::SdcConstraints;

        let tmp = tempfile::tempdir().unwrap();
        let sv_path = tmp.path().join("delayed_vs_fast_gray.sv");
        fs::write(
            &sv_path,
            r#"
module delayed_vs_fast_gray (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    output logic [1:0] fast_out,
    output logic [1:0] slow_out
);
    logic [1:0] fast_cnt;
    logic [3:0] wait_cnt;
    logic [1:0] slow_cnt;
    (* cdc_gray = "true" *) logic [1:0] fast_gray, slow_gray;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            fast_cnt  <= 2'd0;
            fast_gray <= 2'd0;
            wait_cnt  <= 4'd0;
            slow_cnt  <= 2'd0;
            slow_gray <= 2'd0;
        end else begin
            fast_cnt  <= fast_cnt + 2'd1;
            fast_gray <= (fast_cnt + 2'd1) ^ ((fast_cnt + 2'd1) >> 1);
            if (wait_cnt < 4'd10) begin
                wait_cnt <= wait_cnt + 4'd1;
            end else begin
                slow_cnt  <= slow_cnt + 2'd1;
                slow_gray <= (slow_cnt + 2'd1) ^ ((slow_cnt + 2'd1) >> 1);
            end
        end
    end

    logic [1:0] fast_s1, fast_s2, slow_s1, slow_s2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            fast_s1 <= 2'd0;
            fast_s2 <= 2'd0;
            slow_s1 <= 2'd0;
            slow_s2 <= 2'd0;
        end else begin
            fast_s1 <= fast_gray;
            fast_s2 <= fast_s1;
            slow_s1 <= slow_gray;
            slow_s2 <= slow_s1;
        end
    end
    assign fast_out = fast_s2;
    assign slow_out = slow_s2;
endmodule
"#,
        )
        .unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n\
             create_clock -name clk_b -period 14.0 [get_ports clk_b]\n\
             set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n\
             set_input_delay -clock clk_a 1.0 [get_ports rst_n]\n\
             set_output_delay -clock clk_b 1.0 [get_ports {fast_out* slow_out*}]\n",
        )
        .unwrap();
        let out = run_lint(
            &LintRequest {
                top: Some("delayed_vs_fast_gray".into()),
                rtl_files: vec![sv_path],
                sdc: Some(sdc),
                ..LintRequest::default()
            },
            None,
            None,
        )
        .unwrap();
        let base_json: Value = serde_json::from_str(&out.netlist.raw_yosys_json).unwrap();
        let mut obls = generate_obligations(
            &out.netlist,
            &out.setup,
            &out.plan,
            ObligationOptions {
                gray: true,
                ..ObligationOptions::default()
            },
        );
        obls.retain(|o| o.kind == ObligationKind::Gray);
        for o in &mut obls {
            o.depth_hint = if o.sink.contains("slow") { 14 } else { 40 };
        }
        (out.netlist, out.setup, base_json, obls)
    }

    #[test]
    fn batched_full_cone_cover_does_not_credit_short_bound_from_deeper_peer() {
        let (Some(sby_bin), Some(bw_bin)) = (resolve_binary("sby"), resolve_binary("bitwuzla"))
        else {
            return;
        };
        let solver = SelectedSolver {
            name: "bitwuzla",
            bin: Some(bw_bin),
        };
        let (nl, setup, base_json, obls) = delayed_vs_fast_gray_fixture();
        assert_eq!(obls.len(), 2, "{obls:?}");
        let opts = FormalRunOptions {
            bmc_depth: 14,
            max_workers: 1,
            timeout_sec: 15,
            ..FormalRunOptions::default()
        };
        let rows = check_batched_full_cone_covers(
            &sby_bin,
            &solver,
            &base_json,
            &nl,
            &setup,
            &obls,
            &[0, 1],
            &opts,
            Instant::now() + Duration::from_secs(60),
        );
        assert_eq!(rows.len(), 2);
        for (frep, _, hit, _) in rows {
            let want_hit = !obls[frep].sink.contains("slow");
            assert_eq!(hit, want_hit, "sink={} hit={hit}", obls[frep].sink);
        }
    }
}
