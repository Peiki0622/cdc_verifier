//! Flop Census and SETUP-001..005 diagnostics.

use crate::config::CdcConfig;
use crate::ir::netlist::{parse_yosys_bitstring_u64, BitId, CellKind, Netlist, PortDir};
use crate::model::{ClockRelation, Finding, RunProfile, SetupSummary, Severity};
use crate::setup::clock_tree::{
    analyze_clock_tree, ClockAssignStatus, ClockTreeAnalysis, UnassignedReason,
};
use crate::setup::domain_map::{ClockDomainInfo, DomainMap};
use crate::setup::exceptions::PathExceptions;
use crate::setup::reset_tree::{analyze_reset_tree, ResetKind, ResetTreeAnalysis};
use crate::setup::sdc::SdcConstraints;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct SetupOptions {
    pub profile: RunProfile,
    pub clock_trace_depth: usize,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            profile: RunProfile::Engineer,
            clock_trace_depth: 16,
        }
    }
}

#[derive(Debug)]
pub struct SetupResult {
    pub profile: RunProfile,
    pub domain_map: DomainMap,
    pub clock_tree: ClockTreeAnalysis,
    pub reset_tree: ResetTreeAnalysis,
    pub summary: SetupSummary,
    /// Object-level SDC false paths (exempt specific crossings).
    pub path_exceptions: PathExceptions,
}

impl SetupResult {
    pub fn has_blocking_errors(&self) -> bool {
        self.summary
            .findings
            .iter()
            .any(|f| f.severity == Severity::Error)
    }

    pub fn to_domain_map_export(&self, nl: &Netlist) -> DomainMapExport {
        let mut flops = Vec::with_capacity(nl.flop_cells.len());
        for &cid in &nl.flop_cells {
            let cell = nl.cell(cid);
            let domains = match self.clock_tree.flop_assignments.get(&cid) {
                Some(ClockAssignStatus::Assigned { domains, .. }) => domains
                    .iter()
                    .map(|&d| self.domain_map.domain_name(d).to_string())
                    .collect(),
                _ => Vec::new(),
            };
            let reset = match self.reset_tree.flop_resets.get(&cid) {
                Some(ResetKind::Async { source, .. }) => Some(format!("async:{source}")),
                Some(ResetKind::Sync { source, .. }) => Some(format!("sync:{source}")),
                _ => None,
            };
            flops.push(FlopDomainExport {
                name: nl.flop_display_name(cid),
                cell_type: cell.type_name.clone(),
                domains,
                reset,
                src: cell.src.clone(),
            });
        }

        DomainMapExport {
            schema_version: "0.2".to_string(),
            top_module: nl.top_module.clone(),
            domains: self.domain_map.domains.clone(),
            clock_relations: self.domain_map.relation_matrix_json(),
            summary: self.summary.clone(),
            flops,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DomainMapExport {
    pub schema_version: String,
    pub top_module: String,
    pub domains: Vec<ClockDomainInfo>,
    pub clock_relations: BTreeMap<String, BTreeMap<String, ClockRelation>>,
    pub summary: SetupSummary,
    pub flops: Vec<FlopDomainExport>,
}

#[derive(Debug, Serialize)]
pub struct FlopDomainExport {
    pub name: String,
    pub cell_type: String,
    pub domains: Vec<String>,
    pub reset: Option<String>,
    pub src: Option<String>,
}

/// Build `DomainMap`, trace clock/reset trees, and run Flop Census (`SETUP-001..005`).
pub fn run_setup(
    nl: &Netlist,
    config: Option<&CdcConfig>,
    sdc: Option<&SdcConstraints>,
    opts: SetupOptions,
) -> SetupResult {
    let start = Instant::now();
    let domain_map = DomainMap::build(nl, config, sdc, opts.profile);
    let clock_tree = analyze_clock_tree(nl, &domain_map, opts.clock_trace_depth);
    let reset_tree = analyze_reset_tree(nl, &domain_map, &clock_tree);

    let mut findings: Vec<Finding> = domain_map.warnings.clone();
    let mut flops_by_domain: BTreeMap<String, usize> = BTreeMap::new();
    let mut flops_by_reset: BTreeMap<String, usize> = BTreeMap::new();
    let mut assigned_flops = 0usize;
    let mut unassigned_flops = 0usize;
    let mut multi_clock_flops = 0usize;
    let mut unassigned_flop_names = Vec::new();

    for dom in &domain_map.domains {
        flops_by_domain.entry(dom.name.clone()).or_insert(0);
    }

    // Flop clock domain census (SETUP-001 / SETUP-004)
    for &cid in &nl.flop_cells {
        let cell = nl.cell(cid);
        let disp = nl.flop_display_name(cid);
        match clock_tree.flop_assignments.get(&cid) {
            Some(ClockAssignStatus::Assigned { domains, .. }) => {
                assigned_flops += 1;
                if domains.len() > 1 && !domain_map.all_exclusive(domains) {
                    multi_clock_flops += 1;
                    let names: Vec<&str> =
                        domains.iter().map(|&d| domain_map.domain_name(d)).collect();
                    findings.push(Finding::setup(
                        Severity::Error,
                        "SETUP-004",
                        disp,
                        format!(
                            "flop clocked by multiple unresolved domains [{}] (missing set_case_analysis or illegal clock mux)",
                            names.join(", ")
                        ),
                        cell.src.clone(),
                    ));
                }
                for &d in domains {
                    *flops_by_domain
                        .entry(domain_map.domain_name(d).to_string())
                        .or_insert(0) += 1;
                }
            }
            Some(ClockAssignStatus::DepthLimitExceeded { max_depth }) => {
                unassigned_flops += 1;
                unassigned_flop_names.push(disp.clone());
                findings.push(Finding::setup(
                    Severity::Error,
                    "SETUP-001",
                    disp,
                    format!(
                        "clock tree trace exceeded max depth ({max_depth}); raise --clock-trace-depth"
                    ),
                    cell.src.clone(),
                ));
            }
            Some(ClockAssignStatus::Unassigned { reason }) => {
                unassigned_flops += 1;
                unassigned_flop_names.push(disp.clone());
                findings.push(Finding::setup(
                    Severity::Error,
                    "SETUP-001",
                    disp,
                    format_unassigned_clock_reason(nl, "flop", reason),
                    cell.src.clone(),
                ));
            }
            None => {
                unassigned_flops += 1;
                unassigned_flop_names.push(disp);
            }
        }
    }

    // Clocked memory port domain census (SETUP-001 / SETUP-004)
    for &mcid in &nl.mem_cells {
        let cell = nl.cell(mcid);
        let Some(ref mem) = cell.mem_info else {
            continue;
        };
        for pc in &mem.port_clocks {
            if !pc.clocked {
                continue;
            }
            let disp_i = if cell.kind == CellKind::MemWrV2 {
                cell.parameters
                    .get("PORTID")
                    .and_then(|s| parse_yosys_bitstring_u64(s))
                    .map(|v| v as usize)
                    .unwrap_or(0)
            } else {
                pc.port_index
            };
            let port_name = format!(
                "{}.{}{}",
                mem.memid.trim_start_matches('\\'),
                if pc.is_write { "wr" } else { "rd" },
                disp_i
            );
            match clock_tree
                .mem_port_assignments
                .get(&(mcid, pc.is_write, pc.port_index))
            {
                Some(ClockAssignStatus::Assigned { domains, .. }) => {
                    if domains.len() > 1 && !domain_map.all_exclusive(domains) {
                        let names: Vec<&str> =
                            domains.iter().map(|&d| domain_map.domain_name(d)).collect();
                        findings.push(Finding::setup(
                            Severity::Error,
                            "SETUP-004",
                            port_name,
                            format!(
                                "memory port clocked by multiple unresolved domains [{}] (missing set_case_analysis or illegal clock mux)",
                                names.join(", ")
                            ),
                            cell.src.clone(),
                        ));
                    }
                }
                Some(ClockAssignStatus::DepthLimitExceeded { max_depth }) => {
                    findings.push(Finding::setup(
                        Severity::Error,
                        "SETUP-001",
                        port_name,
                        format!(
                            "memory port clock tree trace exceeded max depth ({max_depth}); raise --clock-trace-depth"
                        ),
                        cell.src.clone(),
                    ));
                }
                Some(ClockAssignStatus::Unassigned { reason }) => {
                    findings.push(Finding::setup(
                        Severity::Error,
                        "SETUP-001",
                        port_name,
                        format_unassigned_clock_reason(nl, "memory port", reason),
                        cell.src.clone(),
                    ));
                }
                None => {
                    findings.push(Finding::setup(
                        Severity::Error,
                        "SETUP-001",
                        port_name,
                        "memory port has no resolved clock assignment",
                        cell.src.clone(),
                    ));
                }
            }
        }
    }

    // SETUP-002: Undeclared clock ports discovered during clock tracing
    for port_lbl in &clock_tree.undeclared_clock_ports {
        let sev = match opts.profile {
            RunProfile::Benchmark => Severity::Error,
            RunProfile::Engineer => Severity::Warning,
        };
        findings.push(Finding::setup(
            sev,
            "SETUP-002",
            port_lbl,
            format!(
                "port `{port_lbl}` drives flip-flop clock pin(s) but is not declared in SDC or cdc_config"
            ),
            None,
        ));
    }

    // Reset distribution census
    for &cid in &nl.flop_cells {
        let label = match reset_tree.flop_resets.get(&cid) {
            Some(ResetKind::Async {
                source,
                non_const_aload_data,
                ..
            }) => {
                if *non_const_aload_data {
                    let cell = nl.cell(cid);
                    findings.push(Finding::setup(
                        Severity::Info,
                        "SETUP-004",
                        nl.flop_display_name(cid),
                        format!(
                            "`$aldff` has non-constant async load data `AD` (async reset `{source}`)"
                        ),
                        cell.src.clone(),
                    ));
                }
                format!("async:{source}")
            }
            Some(ResetKind::Sync { source, .. }) => format!("sync:{source}"),
            _ => "none".to_string(),
        };
        *flops_by_reset.entry(label).or_insert(0) += 1;
    }

    // SETUP-003: Unconstrained top-level input data ports
    let mut unconstrained_input_ports = Vec::new();
    for port in &nl.ports {
        if !matches!(port.direction, PortDir::Input | PortDir::Inout) {
            continue;
        }
        let mut unconstrained_bits = 0usize;
        let mut data_bits = 0usize;
        for &bit in &port.bits {
            if domain_map.clock_port_bits.contains(&bit)
                || domain_map.reset_port_bits.contains(&bit)
                || domain_map.case_analysis.contains_key(&bit)
            {
                continue;
            }
            if !domain_map.input_port_bit_domain.contains_key(&bit)
                && reaches_only_async_reset_controls(nl, bit)
            {
                continue;
            }
            data_bits += 1;
            if !domain_map.input_port_bit_domain.contains_key(&bit) {
                unconstrained_bits += 1;
            }
        }
        if data_bits > 0 && unconstrained_bits > 0 {
            unconstrained_input_ports.push(port.name.clone());
            let sev = match opts.profile {
                RunProfile::Benchmark => Severity::Error,
                RunProfile::Engineer => Severity::Warning,
            };
            findings.push(Finding::setup(
                sev,
                "SETUP-003",
                &port.name,
                format!(
                    "input port `{}` has {unconstrained_bits}/{data_bits} bit(s) with no assigned clock domain",
                    port.name
                ),
                None,
            ));
        }
    }

    // SETUP-005: Inferred level-sensitive latches
    for &cid in &nl.latch_cells {
        let cell = nl.cell(cid);
        let sev = match opts.profile {
            RunProfile::Benchmark => Severity::Error,
            RunProfile::Engineer => Severity::Warning,
        };
        findings.push(Finding::setup(
            sev,
            "SETUP-005",
            &cell.name,
            format!(
                "inferred level-sensitive latch `{}` (`{}`)",
                cell.name, cell.type_name
            ),
            cell.src.clone(),
        ));
    }

    let summary = SetupSummary {
        top_module: nl.top_module.clone(),
        profile: opts.profile,
        total_wires: nl.total_wires,
        total_wire_bits: nl.num_bits.saturating_sub(4),
        total_cells: nl.cells.len(),
        total_flops: nl.flop_cells.len(),
        assigned_flops,
        unassigned_flops,
        multi_clock_flops,
        total_latches: nl.latch_cells.len(),
        total_memories: nl.mem_cells.len(),
        total_blackboxes: nl.blackbox_cells.len(),
        flops_by_domain,
        flops_by_reset,
        reset_sync_chains: reset_tree.reset_sync_chains.len(),
        unconstrained_input_ports,
        unassigned_flop_names,
        elapsed_ms: start.elapsed().as_millis() as u64,
        findings,
    };

    let path_exceptions = match opts.profile {
        RunProfile::Engineer => PathExceptions::build(nl, &domain_map, sdc),
        RunProfile::Benchmark => PathExceptions::default(),
    };
    SetupResult {
        profile: opts.profile,
        domain_map,
        clock_tree,
        reset_tree,
        summary,
        path_exceptions,
    }
}

fn format_unassigned_clock_reason(
    nl: &Netlist,
    target_kind: &str,
    reason: &UnassignedReason,
) -> String {
    match reason {
        UnassignedReason::MissingClockPin => format!("{target_kind} has no connected CLK pin"),
        UnassignedReason::ConstClock(b) => {
            format!("{target_kind} CLK is tied to constant {}", nl.bit_label(*b))
        }
        UnassignedReason::UndrivenClock(lbl) => {
            format!("{target_kind} CLK net `{lbl}` is undriven")
        }
        UnassignedReason::UndeclaredClockPort { port_name, bit_pos } => {
            let lbl = nl
                .port_by_name(port_name)
                .map(|p| p.display_bit(*bit_pos as usize))
                .unwrap_or_else(|| format!("{port_name}[{bit_pos}]"));
            format!("{target_kind} CLK traces to undeclared clock port `{lbl}`")
        }
        UnassignedReason::CombinationalCycle(lbl) => {
            format!("{target_kind} CLK traces through combinational cycle at `{lbl}`")
        }
        UnassignedReason::UnsupportedClockDriver {
            cell_type,
            cell_name,
        } => {
            format!("{target_kind} CLK driven by unsupported cell `{cell_name}` (`{cell_type}`)")
        }
    }
}

fn looks_like_reset_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    ["rst", "reset", "clr", "clear", "init"]
        .iter()
        .any(|k| l.contains(k))
}

/// Check whether an unconstrained input bit feeds only asynchronous reset/preset controls
/// (`ARST`/`ALOAD`/`SET`/`CLR`, blackbox reset pins, or the `D` input of a reset-synchronizer flop
/// whose own `ARST` is driven by the same port). Synchronous resets (`SRST` / reset muxes) are
/// sampled on a clock edge and are not exempted here.
pub fn reaches_only_async_reset_controls(nl: &Netlist, start: BitId) -> bool {
    use crate::ir::netlist::CellKind;
    use crate::setup::reset_tree::peel_buf_not;
    let mut stack = vec![start];
    let mut seen = std::collections::HashSet::new();
    let mut any_sink = false;
    while let Some(b) = stack.pop() {
        if !seen.insert(b) {
            continue;
        }
        if seen.len() > 512 || nl.output_port_sinks.contains_key(&b) {
            return false;
        }
        for sink in nl.sinks_of(b) {
            let cell = nl.cell(sink.cell_id);
            let pin = cell
                .inputs
                .get(sink.pin_idx as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or("");
            any_sink = true;
            if cell.kind.is_flop() || cell.kind.is_latch() {
                if matches!(pin, "ARST" | "ALOAD" | "SET" | "CLR" | "R" | "S" | "L") {
                    continue;
                }
                if pin == "D"
                    && cell
                        .ff_info
                        .as_ref()
                        .and_then(|f| f.async_rst_bit)
                        .map(|a| peel_buf_not(nl, a) == start)
                        .unwrap_or(false)
                {
                    continue;
                }
                return false;
            }
            if cell.kind == CellKind::Blackbox && looks_like_reset_name(pin) {
                continue;
            }
            if cell.kind.is_combinational() {
                for (_, outs) in &cell.outputs {
                    stack.extend(outs.iter().copied().filter(|x| !x.is_const()));
                }
                continue;
            }
            return false;
        }
    }
    any_sink
}
