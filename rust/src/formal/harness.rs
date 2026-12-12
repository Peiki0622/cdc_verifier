//! Multi-clock SBY harness & cone-sliced Yosys JSON probe builder.

use super::{ClockPinProbe, FormalObligation, ObligationSpec};
use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist, PortDir};
use crate::model::ClockEdge;
use crate::setup::census::{reaches_only_async_reset_controls, SetupResult};
use crate::setup::clock_tree::ClockAssignStatus;
use crate::setup::reset_tree::ResetKind;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::time::Instant;

pub const HARNESS_TOP: &str = "cdc_formal_harness";
pub const RESET_EDGES: u32 = 4;
pub const LOCAL_RESET_EDGES: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArmRule {
    /// All active (non-inactive) resets must release (`!ra && !ra_q`).
    AllActive,
    /// Resets belonging to `Domains` (plus any shared resets) must release (`!ra && !ra_q`).
    Domains(HashSet<u16>),
    /// Async FIFO: both `wdoms` and `rdoms` must complete reset initialization, and either side's
    /// reset release arms occupancy checking so both staggered release orders are verified.
    FifoEither {
        wdoms: HashSet<u16>,
        rdoms: HashSet<u16>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortRole {
    Clock {
        /// Per-bit tie-off (`true` = completely outside the obligation's cone and input domains).
        bit_inactive: Vec<bool>,
        /// Per-bit static `set_case_analysis` constant, if constrained.
        bit_const: Vec<Option<bool>>,
        /// Per-bit active clock edge (`ClockEdge::Posedge` or `ClockEdge::Negedge`).
        bit_edge: Vec<ClockEdge>,
    },
    Reset {
        /// Per-bit polarity (`true` = active-low, `false` = active-high).
        bit_active_low: Vec<bool>,
        /// Per-bit `(clock_port_name, clock_bit_pos, active_edge)` for local-edge counting & release, if single-domain.
        bit_clocks: Vec<Option<(String, usize, ClockEdge)>>,
        /// Per-bit `DomainId.0` if this reset bit resets exclusively one clock domain (`None` = shared/multi-domain).
        bit_domains: Vec<Option<u16>>,
        /// Per-bit tie-off (`true` = pinned by `set_case_analysis` or outside the obligation's cone).
        bit_inactive: Vec<bool>,
        /// Per-bit static `set_case_analysis` or netlist constant, if constrained.
        bit_const: Vec<Option<bool>>,
    },
    Data {
        /// Per-bit `(clock_port_name, clock_bit_pos, active_edge)` for local-edge input stability, if known.
        bit_clocks: Vec<Option<(String, usize, ClockEdge)>>,
        /// Per-bit static `set_case_analysis` constant, if constrained.
        bit_const: Vec<Option<bool>>,
        /// Per-bit quasi-static flag from `CdcConfig::quasi_static_ports` (held constant after step 0).
        bit_quasi_static: Vec<bool>,
    },
}

#[derive(Debug, Clone)]
pub struct HarnessPort {
    pub name: String,
    pub is_input: bool,
    pub width: usize,
    pub role: PortRole,
}

/// Extra DUT output port (added to the probed JSON netlist) exposing internal `BitId`s.
#[derive(Debug, Clone)]
pub struct HarnessProbe {
    pub name: String,
    pub bits: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct HarnessSpec {
    pub top: String,
    pub ports: Vec<HarnessPort>,
    pub probes: Vec<HarnessProbe>,
    pub arm_rule: ArmRule,
    pub min_reset_edges: u32,
    pub common_reset: bool,
}

fn ones(w: usize) -> String {
    format!("{{{w}{{1'b1}}}}")
}

fn zeros(w: usize) -> String {
    format!("{w}'d0")
}

fn range(w: usize) -> String {
    format!("[{}:0]", w.max(1) - 1)
}

fn reduce_or(exprs: &[String]) -> String {
    if exprs.is_empty() {
        "1'b0".to_string()
    } else {
        format!("|{{{}}}", exprs.join(", "))
    }
}

fn looks_like_reset_port(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l == "rst"
        || l == "srst"
        || l == "reset"
        || l.starts_with("rst_")
        || l.starts_with("srst_")
        || l.starts_with("reset_")
        || l.ends_with("_rst")
        || l.ends_with("_rst_n")
        || l.ends_with("rst_n")
        || l.ends_with("rstn")
        || l.ends_with("reset_n")
        || l.ends_with("resetn")
        || l.ends_with("aresetn")
}

/// Detect synchronous-reset `$mux` select polarity (`Some(active_low)`) for a port bit.
fn sync_reset_mux_polarity(nl: &Netlist, bit: BitId) -> Option<bool> {
    let mut queue = VecDeque::from([(bit, false)]);
    let mut seen = HashSet::from([bit]);
    while let Some((cur, inv)) = queue.pop_front() {
        for sink in nl.sinks_of(cur) {
            let c = nl.cell(sink.cell_id);
            let pin = c
                .inputs
                .get(sink.pin_idx as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or("");
            if matches!(c.kind, CellKind::Buf | CellKind::Not) && seen.len() < 32 {
                let next_inv = if c.kind == CellKind::Buf { inv } else { !inv };
                for (_, outs) in &c.outputs {
                    for &ob in outs {
                        if !ob.is_const() && seen.insert(ob) {
                            queue.push_back((ob, next_inv));
                        }
                    }
                }
            } else if c.kind == CellKind::Mux && pin == "S" {
                let a_const = c
                    .input_bits("A")
                    .is_some_and(|v| !v.is_empty() && v.iter().all(|b| b.is_const()));
                let b_const = c
                    .input_bits("B")
                    .is_some_and(|v| !v.is_empty() && v.iter().all(|b| b.is_const()));
                if a_const != b_const {
                    // Without inversion: `b_const` means `S=1` resets (`active_low = false`),
                    // `a_const` means `S=0` resets (`active_low = true`).
                    let mux_active_low = a_const;
                    return Some(mux_active_low ^ inv);
                }
            }
        }
    }
    None
}
/// Determine whether `start_bit` resets flops in exclusively ONE clock domain (`Some(dom_id)`),
/// vs multiple domains (`None` = shared reset) or zero flops (falls back to `declared_resets`).
/// Strictly distinguishes true reset-control sinks (`ARST`/`SRST` or direct sync-reset `$mux`)
/// from ordinary cross-domain data `D`/`EN` observations so sampling a peer reset never marks it shared.
fn infer_single_reset_domain(nl: &Netlist, setup: &SetupResult, start_bit: BitId) -> Option<u16> {
    if start_bit.is_const() {
        return None;
    }
    let mut queue = VecDeque::from([start_bit]);
    let mut seen = HashSet::from([start_bit]);
    let mut doms: HashSet<u16> = HashSet::new();

    while let Some(cur) = queue.pop_front() {
        for sink in nl.sinks_of(cur) {
            let cell = nl.cell(sink.cell_id);
            let pin = cell
                .inputs
                .get(sink.pin_idx as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or("");
            if cell.kind.is_flop() {
                if matches!(pin, "ARST" | "ALOAD" | "R" | "S" | "CLR" | "SET" | "SRST") {
                    if let Some(ClockAssignStatus::Assigned { domains, .. }) =
                        setup.clock_tree.flop_assignments.get(&sink.cell_id)
                    {
                        for d in domains {
                            doms.insert(d.0);
                            if doms.len() > 1 {
                                return None;
                            }
                        }
                    }
                    if seen.len() < 256 {
                        for (_, outs) in &cell.outputs {
                            for &ob in outs {
                                if !ob.is_const() && seen.insert(ob) {
                                    queue.push_back(ob);
                                }
                            }
                        }
                    }
                }
            } else if matches!(
                cell.kind,
                CellKind::Buf | CellKind::Not | CellKind::And | CellKind::Or
            ) && seen.len() < 256
            {
                for (_, outs) in &cell.outputs {
                    for &ob in outs {
                        if !ob.is_const() && seen.insert(ob) {
                            queue.push_back(ob);
                        }
                    }
                }
            }
        }
    }

    // Also merge domains reached via synchronous-reset `$mux` (`Buf`/`Not` -> constant-arm `$mux.S` -> flop `D`),
    // so a reset driving `ARST` in domain A and a sync-reset `$mux` in domain B is classified as shared (`None`).
    let mut sync_q = VecDeque::from([start_bit]);
    let mut sync_seen = HashSet::from([start_bit]);
    while let Some(cur) = sync_q.pop_front() {
        for sink in nl.sinks_of(cur) {
            let c = nl.cell(sink.cell_id);
            let pin = c
                .inputs
                .get(sink.pin_idx as usize)
                .map(|(n, _)| n.as_str())
                .unwrap_or("");
            if matches!(c.kind, CellKind::Buf | CellKind::Not) && sync_seen.len() < 64 {
                for (_, outs) in &c.outputs {
                    for &ob in outs {
                        if !ob.is_const() && sync_seen.insert(ob) {
                            sync_q.push_back(ob);
                        }
                    }
                }
            } else if c.kind == CellKind::Mux && pin == "S" {
                let a_const = c
                    .input_bits("A")
                    .is_some_and(|v| !v.is_empty() && v.iter().all(|b| b.is_const()));
                let b_const = c
                    .input_bits("B")
                    .is_some_and(|v| !v.is_empty() && v.iter().all(|b| b.is_const()));
                if a_const != b_const {
                    for (_, outs) in &c.outputs {
                        for &yb in outs {
                            for ysink in nl.sinks_of(yb) {
                                let fc = nl.cell(ysink.cell_id);
                                let fpin = fc
                                    .inputs
                                    .get(ysink.pin_idx as usize)
                                    .map(|(n, _)| n.as_str())
                                    .unwrap_or("");
                                if fc.kind.is_flop() && fpin == "D" {
                                    if let Some(ClockAssignStatus::Assigned { domains, .. }) =
                                        setup.clock_tree.flop_assignments.get(&ysink.cell_id)
                                    {
                                        for d in domains {
                                            doms.insert(d.0);
                                            if doms.len() > 1 {
                                                return None;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !doms.is_empty() {
        return (doms.len() == 1).then(|| *doms.iter().next().unwrap());
    }

    setup
        .domain_map
        .declared_resets
        .get(&start_bit)
        .and_then(|r| r.expected_domain.map(|d| d.0))
}

fn collect_probe_domains(nl: &Netlist, setup: &SetupResult, probe_bits: &[u32]) -> HashSet<u16> {
    let mut doms = HashSet::new();
    let mut q: VecDeque<BitId> = probe_bits
        .iter()
        .map(|&b| BitId(b))
        .filter(|b| !b.is_const())
        .collect();
    let mut seen: HashSet<BitId> = q.iter().copied().collect();
    while let Some(cur) = q.pop_front() {
        match nl.driver_of(cur) {
            Some(BitDriver::Port { .. }) => {
                if let Some(d) = setup.domain_map.input_port_bit_domain.get(&cur) {
                    doms.insert(d.0);
                }
            }
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if c.kind.is_flop() {
                    if let Some(ClockAssignStatus::Assigned { domains, .. }) =
                        setup.clock_tree.flop_assignments.get(&cell_id)
                    {
                        for d in domains {
                            doms.insert(d.0);
                        }
                    }
                } else if c.kind.is_combinational() && seen.len() < 128 {
                    for (_, ins) in &c.inputs {
                        for &ib in ins {
                            if !ib.is_const() && seen.insert(ib) {
                                q.push_back(ib);
                            }
                        }
                    }
                }
            }
            None => {}
        }
    }
    doms
}

fn collect_clock_pin_domains(nl: &Netlist, setup: &SetupResult, cp: ClockPinProbe) -> HashSet<u16> {
    let mut doms = HashSet::new();
    let mut q = VecDeque::from([BitId(cp.bit_id)]);
    let mut seen = HashSet::from([BitId(cp.bit_id)]);
    while let Some(cur) = q.pop_front() {
        if let Some(ds) = setup.domain_map.bit_to_clock_domains.get(&cur) {
            for d in ds {
                doms.insert(d.0);
            }
            continue;
        }
        if let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) {
            let c = nl.cell(cell_id);
            if c.kind.is_combinational() && seen.len() < 32 {
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        if !ib.is_const() && seen.insert(ib) {
                            q.push_back(ib);
                        }
                    }
                }
            }
        }
    }
    doms
}

/// Derive `ArmRule` strictly from `(nl, setup, spec)` so `harness_sv` and `cone_isomorphism_key`
/// stay 1:1 consistent.
fn spec_arm_rule(nl: &Netlist, setup: &SetupResult, spec: &ObligationSpec) -> ArmRule {
    match spec {
        ObligationSpec::Gray { bus_bits } => {
            let src = collect_probe_domains(nl, setup, bus_bits);
            if src.is_empty() {
                ArmRule::AllActive
            } else {
                ArmRule::Domains(src)
            }
        }
        ObligationSpec::Fifo {
            wgray_bits,
            rgray_bits,
            ..
        } => {
            let wdoms = collect_probe_domains(nl, setup, wgray_bits);
            let mut rdoms = collect_probe_domains(nl, setup, rgray_bits);
            for d in &wdoms {
                rdoms.remove(d);
            }
            if !wdoms.is_empty() && !rdoms.is_empty() {
                ArmRule::FifoEither { wdoms, rdoms }
            } else if !wdoms.is_empty() {
                ArmRule::Domains(wdoms)
            } else if !rdoms.is_empty() {
                ArmRule::Domains(rdoms)
            } else {
                ArmRule::AllActive
            }
        }
        ObligationSpec::Reconvergence {
            lane_src_bits,
            dst_clk,
            ..
        } => {
            let mut doms = collect_probe_domains(nl, setup, lane_src_bits);
            doms.extend(collect_clock_pin_domains(nl, setup, *dst_clk));
            if doms.is_empty() {
                ArmRule::AllActive
            } else {
                ArmRule::Domains(doms)
            }
        }
        ObligationSpec::PayloadStability {
            payload_bits,
            dst_clk,
            clock_ratio,
            ..
        } => {
            let mut doms = collect_probe_domains(nl, setup, payload_bits);
            doms.extend(collect_clock_pin_domains(nl, setup, *dst_clk));
            if let Some((sc, _, _)) = clock_ratio {
                doms.extend(collect_clock_pin_domains(nl, setup, *sc));
            }
            if doms.is_empty() {
                ArmRule::AllActive
            } else {
                ArmRule::Domains(doms)
            }
        }
        ObligationSpec::Pulse {
            src_clk, dst_clk, ..
        } => {
            let mut doms = collect_clock_pin_domains(nl, setup, *src_clk);
            doms.extend(collect_clock_pin_domains(nl, setup, *dst_clk));
            if doms.is_empty() {
                ArmRule::AllActive
            } else {
                ArmRule::Domains(doms)
            }
        }
    }
}

/// Build top-level `HarnessPort` descriptors from `Netlist` + `SetupResult` (supports both
/// declarative `cdc_config.json` and SDC-only designs with inferred async/sync resets).
pub fn build_harness_ports(nl: &Netlist, setup: &SetupResult) -> Vec<HarnessPort> {
    let dm = &setup.domain_map;

    // Map `DomainId -> unique (clock_port_name, bit_pos, domain_edge)` for primary clock input ports.
    let mut dom_to_clk_port: HashMap<u16, Option<(String, usize, ClockEdge)>> = HashMap::new();
    for port in &nl.ports {
        if !matches!(port.direction, PortDir::Input | PortDir::Inout) {
            continue;
        }
        for (bpos, &bit) in port.bits.iter().enumerate() {
            if bit.is_const() || dm.case_analysis.contains_key(&bit) {
                continue;
            }
            if let Some(doms) = dm.bit_to_clock_domains.get(&bit) {
                for d in doms {
                    let cand = (port.name.clone(), bpos, dm.domains[d.0 as usize].edge);
                    dom_to_clk_port
                        .entry(d.0)
                        .and_modify(|slot| {
                            if slot.as_ref() != Some(&cand) {
                                *slot = None;
                            }
                        })
                        .or_insert_with(|| Some(cand));
                }
            }
        }
    }

    // Collect inferred async & sync reset polarities by source label from `ResetTreeAnalysis`.
    let mut inferred_rst_active_low: HashMap<String, bool> = HashMap::new();
    for rk in setup.reset_tree.flop_resets.values() {
        match rk {
            ResetKind::Async {
                source, active_low, ..
            }
            | ResetKind::Sync { source, active_low } => {
                inferred_rst_active_low
                    .entry(source.clone())
                    .or_insert(*active_low);
            }
            ResetKind::None => {}
        }
    }

    let mut bit_rst_active_low: HashMap<BitId, bool> = HashMap::new();
    for &cid in &nl.flop_cells {
        let Some(ref ff) = nl.cell(cid).ff_info else {
            continue;
        };
        for pos in 0..ff.q_bits.len().max(1) {
            for (_, root, assert_hi, _) in
                crate::setup::reset_tree::async_reset_controls_of_flop_bit(nl, dm, cid, pos)
            {
                bit_rst_active_low.entry(root).or_insert(!assert_hi);
            }
        }
        if let Some(srst) = ff.sync_rst_bit {
            if let Some((root, assert_hi)) = crate::setup::reset_tree::peel_ctrl_root(
                nl,
                dm,
                srst,
                ff.sync_rst_active_high,
                false,
            ) {
                bit_rst_active_low.entry(root).or_insert(!assert_hi);
            }
        }
    }

    let mut out = Vec::with_capacity(nl.ports.len());
    for port in &nl.ports {
        let w = port.bits.len().max(1);
        let is_input = matches!(port.direction, PortDir::Input | PortDir::Inout);
        if !is_input {
            out.push(HarnessPort {
                name: port.name.clone(),
                is_input: false,
                width: w,
                role: PortRole::Data {
                    bit_clocks: Vec::new(),
                    bit_const: Vec::new(),
                    bit_quasi_static: Vec::new(),
                },
            });
            continue;
        }

        let non_const: Vec<BitId> = port
            .bits
            .iter()
            .copied()
            .filter(|b| !b.is_const())
            .collect();
        if !non_const.is_empty() && non_const.iter().all(|b| dm.clock_port_bits.contains(b)) {
            let bit_const: Vec<Option<bool>> = port
                .bits
                .iter()
                .map(|b| dm.case_analysis.get(b).copied().or_else(|| b.const_bool()))
                .collect();
            let bit_inactive = bit_const.iter().map(Option::is_some).collect();
            let bit_edge = port
                .bits
                .iter()
                .map(|b| {
                    dm.bit_to_clock_domains
                        .get(b)
                        .filter(|ds| {
                            !ds.is_empty()
                                && ds
                                    .iter()
                                    .all(|d| dm.domains[d.0 as usize].edge == ClockEdge::Negedge)
                        })
                        .map(|_| ClockEdge::Negedge)
                        .unwrap_or(ClockEdge::Posedge)
                })
                .collect();
            out.push(HarnessPort {
                name: port.name.clone(),
                is_input: true,
                width: w,
                role: PortRole::Clock {
                    bit_inactive,
                    bit_const,
                    bit_edge,
                },
            });
            continue;
        }

        let is_reset = !non_const.is_empty()
            && non_const.iter().any(|b| !dm.case_analysis.contains_key(b))
            && non_const.iter().all(|&b| {
                dm.reset_port_bits.contains(&b)
                    || reaches_only_async_reset_controls(nl, b)
                    || (looks_like_reset_port(&port.name)
                        && (bit_rst_active_low.contains_key(&b)
                            || inferred_rst_active_low.contains_key(&nl.bit_label(b))
                            || (w == 1 && inferred_rst_active_low.contains_key(&port.name))
                            || sync_reset_mux_polarity(nl, b).is_some()))
            });
        if is_reset {
            let name_active_low = {
                let lower = port.name.to_ascii_lowercase();
                lower.ends_with("_n") || lower.ends_with("rstn") || lower.ends_with("resetn")
            };
            let mut bit_active_low = Vec::with_capacity(w);
            let mut bit_clocks = Vec::with_capacity(w);
            let mut bit_domains = Vec::with_capacity(w);
            let mut bit_const = Vec::with_capacity(w);
            let mut bit_inactive = Vec::with_capacity(w);
            for &bit in &port.bits {
                let cval = dm
                    .case_analysis
                    .get(&bit)
                    .copied()
                    .or_else(|| bit.const_bool());
                let active_low = dm
                    .declared_resets
                    .get(&bit)
                    .map(|r| r.active_low)
                    .or_else(|| bit_rst_active_low.get(&bit).copied())
                    .or_else(|| sync_reset_mux_polarity(nl, bit))
                    .or_else(|| inferred_rst_active_low.get(&nl.bit_label(bit)).copied())
                    .or_else(|| {
                        (w == 1)
                            .then(|| inferred_rst_active_low.get(&port.name).copied())
                            .flatten()
                    })
                    .unwrap_or(name_active_low);
                let dom_opt = infer_single_reset_domain(nl, setup, bit);
                let clk_opt = dom_opt.and_then(|d| dom_to_clk_port.get(&d).cloned().flatten());
                bit_active_low.push(active_low);
                bit_domains.push(dom_opt);
                bit_clocks.push(clk_opt);
                bit_inactive.push(cval.is_some());
                bit_const.push(cval);
            }
            out.push(HarnessPort {
                name: port.name.clone(),
                is_input: true,
                width: w,
                role: PortRole::Reset {
                    bit_active_low,
                    bit_clocks,
                    bit_domains,
                    bit_inactive,
                    bit_const,
                },
            });
            continue;
        }

        let mut bit_clocks = Vec::with_capacity(w);
        let mut bit_const = Vec::with_capacity(w);
        let mut bit_quasi_static = Vec::with_capacity(w);
        for &bit in &port.bits {
            bit_const.push(dm.case_analysis.get(&bit).copied());
            bit_quasi_static.push(dm.quasi_static_port_bits.contains(&bit));
            let clk_ref = dm
                .input_port_bit_domain
                .get(&bit)
                .and_then(|d| dom_to_clk_port.get(&d.0).cloned().flatten())
                .map(|(cp, cb, dom_edge)| {
                    let edge = dm
                        .input_port_bit_edge
                        .get(&bit)
                        .copied()
                        .unwrap_or(dom_edge);
                    (cp, cb, edge)
                });
            bit_clocks.push(clk_ref);
        }
        out.push(HarnessPort {
            name: port.name.clone(),
            is_input: true,
            width: w,
            role: PortRole::Data {
                bit_clocks,
                bit_const,
                bit_quasi_static,
            },
        });
    }
    out
}

fn is_all_const_data(p: &HarnessPort) -> Option<String> {
    let PortRole::Data { bit_const, .. } = &p.role else {
        return None;
    };
    let w = p.width.max(1);
    if bit_const.len() != w || !bit_const.iter().all(Option::is_some) {
        return None;
    }
    if bit_const.iter().all(|c| *c == Some(false)) {
        return Some(zeros(w));
    }
    let msb_to_lsb: String = bit_const
        .iter()
        .rev()
        .map(|c| if *c == Some(true) { '1' } else { '0' })
        .collect();
    Some(format!("{w}'b{msb_to_lsb}"))
}

/// Render a DUT module or port identifier as an IEEE 1800-2017 §5.6.1 escaped identifier
/// (`\<name> `), which is lexically equivalent to `<name>` for simple names and escapes
/// every SystemVerilog reserved word and special character without maintaining a keyword table.
pub fn sv_ident(raw: &str) -> String {
    let s = raw.strip_prefix('\\').unwrap_or(raw).trim_end();
    format!("\\{s} ")
}

fn port_local_ident(idx: usize, raw_name: &str) -> String {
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
    format!("__port_{idx}_{clean}")
}

fn build_armed_expr(
    ports: &[HarnessPort],
    arm_rule: &ArmRule,
    min_edges: u32,
    has_shared_reset: bool,
) -> String {
    let mut conds = vec!["(step > 8'd4)".to_string()];
    if has_shared_reset {
        conds.push("all_clks_reset".to_string());
    }
    let mut fifo_w_rel: Vec<String> = Vec::new();
    let mut fifo_r_rel: Vec<String> = Vec::new();
    for (idx, p) in ports.iter().enumerate() {
        if !p.is_input {
            continue;
        }
        let PortRole::Reset {
            bit_domains,
            bit_inactive,
            ..
        } = &p.role
        else {
            continue;
        };
        for b in 0..p.width.max(1) {
            if bit_inactive.get(b).copied().unwrap_or(false) {
                continue;
            }
            let dom_opt = bit_domains.get(b).copied().flatten();
            match (dom_opt, arm_rule) {
                (None, _) | (_, ArmRule::AllActive) => {
                    conds.push(format!("!__ra_{idx}[{b}]"));
                    conds.push(format!("!__ra_q_{idx}[{b}]"));
                }
                (Some(d), ArmRule::Domains(set)) => {
                    if set.contains(&d) {
                        conds.push(format!("!__ra_{idx}[{b}]"));
                        conds.push(format!("!__ra_q_{idx}[{b}]"));
                    }
                }
                (Some(d), ArmRule::FifoEither { wdoms, rdoms }) => {
                    if wdoms.contains(&d) {
                        conds.push(format!(
                            "((!__ra_{idx}[{b}] && !__ra_q_{idx}[{b}]) || __rcnt_{idx}_{b} >= 4'd{min_edges})"
                        ));
                        fifo_w_rel.push(format!("(!__ra_{idx}[{b}] && !__ra_q_{idx}[{b}])"));
                    } else if rdoms.contains(&d) {
                        conds.push(format!(
                            "((!__ra_{idx}[{b}] && !__ra_q_{idx}[{b}]) || __rcnt_{idx}_{b} >= 4'd{min_edges})"
                        ));
                        fifo_r_rel.push(format!("(!__ra_{idx}[{b}] && !__ra_q_{idx}[{b}])"));
                    }
                }
            }
        }
    }
    if matches!(arm_rule, ArmRule::FifoEither { .. }) {
        match (!fifo_w_rel.is_empty(), !fifo_r_rel.is_empty()) {
            (true, true) => conds.push(format!(
                "(({}) || ({}))",
                fifo_w_rel.join(" && "),
                fifo_r_rel.join(" && ")
            )),
            (true, false) => conds.extend(fifo_w_rel),
            (false, true) => conds.extend(fifo_r_rel),
            (false, false) => {}
        }
    }
    conds.join(" && ")
}

/// Render the multi-clock SBY harness module.
/// `decls` holds property wires/regs, `seq_body` holds `@(posedge gclk)` updates, and `props`
/// holds `always @*` assumptions, assertions, and non-vacuity covers.
pub fn harness_sv(spec: &HarnessSpec, decls: &str, seq_body: &str, props: &str) -> String {
    let min_edges = spec.min_reset_edges.clamp(1, 12);
    let shared_edges = min_edges.max(RESET_EDGES);
    let mut s = String::new();
    let _ = writeln!(s, "module {HARNESS_TOP};");
    let _ = writeln!(s, "  (* gclk *) reg gclk;");
    let _ = writeln!(s, "  reg [7:0] step = 8'd0;");

    let mut rose_names: Vec<String> = Vec::new();
    let mut clk_reset_terms: Vec<String> = Vec::new();
    let mut active_ra_bits: Vec<String> = Vec::new();
    let mut shared_ra_bits: Vec<String> = Vec::new();
    let locals: Vec<String> = spec
        .ports
        .iter()
        .enumerate()
        .map(|(i, p)| port_local_ident(i, &p.name))
        .collect();
    let clock_ports: HashMap<&str, usize> = spec
        .ports
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_input && matches!(p.role, PortRole::Clock { .. }))
        .map(|(i, p)| (p.name.as_str(), i))
        .collect();

    for (idx, p) in spec.ports.iter().enumerate() {
        let w = p.width.max(1);
        let r = range(w);
        let n = &locals[idx];
        if !p.is_input {
            let _ = writeln!(s, "  wire {r} {n};");
            continue;
        }
        if let Some(lit) = is_all_const_data(p) {
            let _ = writeln!(s, "  wire {r} {n} = {lit};");
            continue;
        }
        let init = match &p.role {
            PortRole::Reset {
                bit_active_low,
                bit_const,
                ..
            } => {
                let bit_init_one = |b: usize| -> bool {
                    match bit_const.get(b).copied().flatten() {
                        Some(val) => val,
                        None => !bit_active_low.get(b).copied().unwrap_or(true),
                    }
                };
                if (0..w).all(|b| !bit_init_one(b)) {
                    zeros(w)
                } else if (0..w).all(bit_init_one) {
                    ones(w)
                } else {
                    let msb_to_lsb: String = (0..w)
                        .rev()
                        .map(|b| if bit_init_one(b) { '1' } else { '0' })
                        .collect();
                    format!("{w}'b{msb_to_lsb}")
                }
            }
            PortRole::Clock { bit_const, .. } if bit_const.contains(&Some(true)) => {
                let msb_to_lsb: String = (0..w)
                    .rev()
                    .map(|b| {
                        if bit_const.get(b).copied().flatten() == Some(true) {
                            '1'
                        } else {
                            '0'
                        }
                    })
                    .collect();
                format!("{w}'b{msb_to_lsb}")
            }
            _ => zeros(w),
        };
        let _ = writeln!(s, "  (* anyseq *) reg {r} {n};");
        let _ = writeln!(s, "  reg {r} {n}_q = {init};");
        match &p.role {
            PortRole::Clock {
                bit_inactive,
                bit_edge,
                ..
            } => {
                let _ = writeln!(s, "  wire {r} __rose_{idx} = {n} & ~{n}_q;");
                let _ = writeln!(s, "  wire {r} __fell_{idx} = ~{n} & {n}_q;");
                for b in 0..w {
                    if bit_inactive.get(b).copied().unwrap_or(false) {
                        continue;
                    }
                    let _ = writeln!(s, "  reg [3:0] __clk_rcnt_{idx}_{b} = 4'd0;");
                    clk_reset_terms.push(format!("(__clk_rcnt_{idx}_{b} >= 4'd{min_edges})"));
                    let edge = bit_edge.get(b).copied().unwrap_or(ClockEdge::Posedge);
                    rose_names.push(clk_bit_active_expr(idx, b, edge));
                }
            }
            PortRole::Reset {
                bit_active_low,
                bit_clocks,
                bit_inactive,
                ..
            } => {
                if (0..w).all(|b| bit_active_low.get(b).copied().unwrap_or(true)) {
                    let _ = writeln!(s, "  wire {r} __ra_{idx} = ~{n};");
                    let _ = writeln!(s, "  wire {r} __ra_q_{idx} = ~{n}_q;");
                } else if (0..w).all(|b| !bit_active_low.get(b).copied().unwrap_or(true)) {
                    let _ = writeln!(s, "  wire {r} __ra_{idx} = {n};");
                    let _ = writeln!(s, "  wire {r} __ra_q_{idx} = {n}_q;");
                } else {
                    let mask: String = (0..w)
                        .rev()
                        .map(|b| {
                            if bit_active_low.get(b).copied().unwrap_or(true) {
                                '1'
                            } else {
                                '0'
                            }
                        })
                        .collect();
                    let _ = writeln!(s, "  wire {r} __ra_{idx} = {n} ^ {w}'b{mask};");
                    let _ = writeln!(s, "  wire {r} __ra_q_{idx} = {n}_q ^ {w}'b{mask};");
                }
                for b in 0..w {
                    if bit_inactive.get(b).copied().unwrap_or(false) {
                        continue;
                    }
                    let _ = writeln!(s, "  reg [3:0] __rcnt_{idx}_{b} = 4'd0;");
                    active_ra_bits.push(format!("__ra_{idx}[{b}]"));
                    let has_local = bit_clocks
                        .get(b)
                        .and_then(|c| c.as_ref())
                        .is_some_and(|(cp, _, _)| clock_ports.contains_key(cp.as_str()));
                    if !has_local {
                        shared_ra_bits.push(format!("__ra_{idx}[{b}]"));
                    }
                }
            }
            PortRole::Data { .. } => {}
        }
    }
    for pr in &spec.probes {
        let _ = writeln!(s, "  wire {} {};", range(pr.bits.len()), pr.name);
    }

    let conns: Vec<String> = spec
        .ports
        .iter()
        .enumerate()
        .map(|(i, p)| format!(".{}({})", sv_ident(&p.name), locals[i]))
        .chain(
            spec.probes
                .iter()
                .map(|p| format!(".{}({})", sv_ident(&p.name), p.name)),
        )
        .collect();
    let _ = writeln!(s, "  {} dut ({});", sv_ident(&spec.top), conns.join(", "));

    let all_clks_ok = if clk_reset_terms.is_empty() {
        "1'b1".to_string()
    } else {
        clk_reset_terms.join(" && ")
    };
    let has_shared = !shared_ra_bits.is_empty();
    let use_common_window = spec.common_reset && !active_ra_bits.is_empty();
    let need_clk_reset_gate = has_shared || use_common_window;
    let _ = writeln!(s, "  wire rose_any = {};", reduce_or(&rose_names));
    let _ = writeln!(s, "  wire all_clks_reset = {all_clks_ok};");
    let armed_expr = build_armed_expr(&spec.ports, &spec.arm_rule, min_edges, need_clk_reset_gate);
    let _ = writeln!(s, "  wire armed = {armed_expr};");
    s.push_str(decls);

    let _ = writeln!(s, "  always @(posedge gclk) begin");
    let _ = writeln!(s, "    if (step != 8'hFF) step <= step + 8'd1;");
    if need_clk_reset_gate {
        let gate_bits = if use_common_window {
            &active_ra_bits
        } else {
            &shared_ra_bits
        };
        let gate_all = format!("&{{{}}}", gate_bits.join(", "));
        for (idx, p) in spec
            .ports
            .iter()
            .enumerate()
            .filter(|(_, p)| p.is_input && matches!(p.role, PortRole::Clock { .. }))
        {
            let PortRole::Clock {
                bit_inactive,
                bit_edge,
                ..
            } = &p.role
            else {
                continue;
            };
            for b in 0..p.width.max(1) {
                if bit_inactive.get(b).copied().unwrap_or(false) {
                    continue;
                }
                let edge = bit_edge.get(b).copied().unwrap_or(ClockEdge::Posedge);
                let act = clk_bit_active_expr(idx, b, edge);
                let _ = writeln!(
                    s,
                    "    if ({gate_all} && {act} && __clk_rcnt_{idx}_{b} != 4'd{min_edges}) __clk_rcnt_{idx}_{b} <= __clk_rcnt_{idx}_{b} + 4'd1;"
                );
            }
        }
    }
    for (idx, p) in spec
        .ports
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_input && is_all_const_data(p).is_none())
    {
        let n = &locals[idx];
        if let PortRole::Reset {
            bit_clocks,
            bit_inactive,
            ..
        } = &p.role
        {
            for b in 0..p.width.max(1) {
                if bit_inactive.get(b).copied().unwrap_or(false) {
                    continue;
                }
                let (rclk, cap) =
                    match bit_clocks
                        .get(b)
                        .and_then(|c| c.as_ref())
                        .and_then(|(cp, cb, edge)| {
                            clock_ports.get(cp.as_str()).map(|&ci| (ci, *cb, *edge))
                        }) {
                        Some((ci, cb, edge)) => (clk_bit_active_expr(ci, cb, edge), min_edges),
                        None => ("rose_any".to_string(), shared_edges),
                    };
                let _ = writeln!(
                    s,
                    "    if (__ra_{idx}[{b}] && {rclk} && __rcnt_{idx}_{b} != 4'd{cap}) __rcnt_{idx}_{b} <= __rcnt_{idx}_{b} + 4'd1;"
                );
            }
        }
        let _ = writeln!(s, "    {n}_q <= {n};");
    }
    s.push_str(seq_body);
    let _ = writeln!(s, "  end");

    let _ = writeln!(s, "  always @* begin");
    for (idx, p) in spec
        .ports
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_input && is_all_const_data(p).is_none())
    {
        let w = p.width.max(1);
        let n = &locals[idx];
        match &p.role {
            PortRole::Clock {
                bit_inactive,
                bit_const,
                ..
            } => {
                if bit_const.iter().all(Option::is_none) {
                    let _ = writeln!(s, "    if (step == 0) assume ({n} == {});", zeros(w));
                    for b in 0..w {
                        if bit_inactive.get(b).copied().unwrap_or(false) {
                            let _ = writeln!(s, "    assume ({n}[{b}] == 1'b0);");
                        }
                    }
                } else {
                    for b in 0..w {
                        if let Some(val) = bit_const.get(b).copied().flatten() {
                            let v = if val { "1'b1" } else { "1'b0" };
                            let _ = writeln!(s, "    assume ({n}[{b}] == {v});");
                        } else if bit_inactive.get(b).copied().unwrap_or(false) {
                            let _ = writeln!(s, "    assume ({n}[{b}] == 1'b0);");
                        } else {
                            let _ = writeln!(s, "    if (step == 0) assume ({n}[{b}] == 1'b0);");
                        }
                    }
                }
            }
            PortRole::Reset {
                bit_clocks,
                bit_inactive,
                bit_const,
                ..
            } => {
                for b in 0..w {
                    if let Some(val) = bit_const.get(b).copied().flatten() {
                        let v = if val { "1'b1" } else { "1'b0" };
                        let _ = writeln!(s, "    assume ({n}[{b}] == {v});");
                        continue;
                    }
                    if bit_inactive.get(b).copied().unwrap_or(false) {
                        let _ = writeln!(s, "    assume (__ra_{idx}[{b}] == 1'b0);");
                        continue;
                    }
                    let _ = writeln!(s, "    if (step == 0) assume (__ra_{idx}[{b}] == 1'b1);");
                    let _ = writeln!(
                        s,
                        "    if (step != 0 && !__ra_q_{idx}[{b}]) assume (!__ra_{idx}[{b}]);"
                    );
                    match bit_clocks
                        .get(b)
                        .and_then(|c| c.as_ref())
                        .and_then(|(cp, cb, edge)| {
                            clock_ports.get(cp.as_str()).map(|&ci| (ci, *cb, *edge))
                        }) {
                        Some((ci, cb, edge)) => {
                            let common_guard = if use_common_window {
                                " && all_clks_reset"
                            } else {
                                ""
                            };
                            let act = clk_bit_active_expr(ci, cb, edge);
                            let _ = writeln!(
                                s,
                                "    if (step != 0 && !__ra_{idx}[{b}] && __ra_q_{idx}[{b}]) assume ({act}{common_guard} && __rcnt_{idx}_{b} >= 4'd{min_edges});"
                            );
                        }
                        None => {
                            let _ = writeln!(
                                s,
                                "    if (step != 0 && !__ra_{idx}[{b}] && __ra_q_{idx}[{b}]) assume (rose_any && all_clks_reset && __rcnt_{idx}_{b} >= 4'd{shared_edges});"
                            );
                        }
                    }
                }
            }
            PortRole::Data {
                bit_clocks,
                bit_const,
                bit_quasi_static,
            } => {
                let all_qstatic = !bit_quasi_static.is_empty()
                    && bit_quasi_static.len() == w
                    && bit_quasi_static.iter().all(|&q| q)
                    && bit_const.iter().all(Option::is_none);
                let any_qstatic = bit_quasi_static.iter().any(|&q| q);
                let uniform_clk = if !all_qstatic
                    && !any_qstatic
                    && !bit_clocks.is_empty()
                    && bit_const.iter().all(Option::is_none)
                    && bit_clocks.iter().all(|c| c == &bit_clocks[0])
                {
                    Some(&bit_clocks[0])
                } else {
                    None
                };
                if all_qstatic {
                    let _ = writeln!(s, "    if (step != 0) assume ({n} == {n}_q);");
                } else if let Some(opt_clk) = uniform_clk {
                    let cond = match opt_clk.as_ref().and_then(|(cp, cb, edge)| {
                        clock_ports.get(cp.as_str()).map(|&ci| (ci, *cb, *edge))
                    }) {
                        Some((ci, cb, edge)) => format!("!{}", clk_bit_active_expr(ci, cb, edge)),
                        None => "!rose_any".to_string(),
                    };
                    let _ = writeln!(s, "    if (step != 0 && {cond}) assume ({n} == {n}_q);");
                } else {
                    for b in 0..w {
                        if let Some(Some(val)) = bit_const.get(b) {
                            let v = if *val { "1'b1" } else { "1'b0" };
                            let _ = writeln!(s, "    assume ({n}[{b}] == {v});");
                        } else if bit_quasi_static.get(b).copied().unwrap_or(false) {
                            let _ = writeln!(s, "    if (step != 0) assume ({n}[{b}] == {n}_q[{b}]);");
                        } else {
                            let cond = match bit_clocks.get(b).and_then(|c| c.as_ref()).and_then(
                                |(cp, cb, edge)| {
                                    clock_ports.get(cp.as_str()).map(|&ci| (ci, *cb, *edge))
                                },
                            ) {
                                Some((ci, cb, edge)) => {
                                    format!("!{}", clk_bit_active_expr(ci, cb, edge))
                                }
                                None => "!rose_any".to_string(),
                            };
                            let _ = writeln!(
                                s,
                                "    if (step != 0 && {cond}) assume ({n}[{b}] == {n}_q[{b}]);"
                            );
                        }
                    }
                }
            }
        }
    }
    s.push_str(props);
    let _ = writeln!(s, "  end");
    let _ = writeln!(s, "endmodule");
    s
}

fn clk_bit_active_expr(ci: usize, cb: usize, edge: ClockEdge) -> String {
    match edge {
        ClockEdge::Posedge => format!("__rose_{ci}[{cb}]"),
        ClockEdge::Negedge => format!("__fell_{ci}[{cb}]"),
    }
}

fn clk_edge_expr(var_now: &str, var_prev: &str, edge: ClockEdge) -> String {
    match edge {
        ClockEdge::Posedge => format!("({var_now} & ~{var_prev})"),
        ClockEdge::Negedge => format!("(~{var_now} & {var_prev})"),
    }
}

fn prune_inactive_clocks(nl: &Netlist, ports: &mut [HarnessPort], active: &HashSet<BitId>) {
    let mut needed: HashSet<(String, usize)> = HashSet::new();
    for hp in ports.iter() {
        if !hp.is_input {
            continue;
        }
        match &hp.role {
            PortRole::Reset {
                bit_clocks,
                bit_inactive,
                ..
            } => {
                for (b, clk_opt) in bit_clocks.iter().enumerate() {
                    if !bit_inactive.get(b).copied().unwrap_or(false) {
                        if let Some((cp, cb, _)) = clk_opt {
                            needed.insert((cp.clone(), *cb));
                        }
                    }
                }
            }
            PortRole::Data {
                bit_clocks,
                bit_const,
                ..
            } => {
                for (b, clk_opt) in bit_clocks.iter().enumerate() {
                    if bit_const.get(b).copied().flatten().is_none() {
                        if let Some((cp, cb, _)) = clk_opt {
                            needed.insert((cp.clone(), *cb));
                        }
                    }
                }
            }
            PortRole::Clock { .. } => {}
        }
    }
    for hp in ports.iter_mut() {
        if !hp.is_input {
            continue;
        }
        let Some(&pidx) = nl.port_by_name.get(&hp.name) else {
            continue;
        };
        let nl_port = &nl.ports[pidx];
        if let PortRole::Clock { bit_inactive, .. } = &mut hp.role {
            for (b, &bid) in nl_port.bits.iter().enumerate() {
                if !bid.is_const()
                    && !active.contains(&bid)
                    && !needed.contains(&(hp.name.clone(), b))
                {
                    if let Some(slot) = bit_inactive.get_mut(b) {
                        *slot = true;
                    }
                }
            }
        }
    }
}

/// Collect the netlist probes required by `spec` without rendering SystemVerilog harness text.
pub fn obligation_probes(spec: &ObligationSpec) -> Vec<HarnessProbe> {
    match spec {
        ObligationSpec::Gray { bus_bits } => vec![HarnessProbe {
            name: "cdcprobe_0".into(),
            bits: bus_bits.clone(),
        }],
        ObligationSpec::Reconvergence {
            lane_src_bits,
            dst_clk,
        } => vec![
            HarnessProbe {
                name: "cdcprobe_0".into(),
                bits: lane_src_bits.clone(),
            },
            HarnessProbe {
                name: "cdcprobe_clk".into(),
                bits: vec![dst_clk.bit_id],
            },
        ],
        ObligationSpec::PayloadStability {
            payload_bits,
            cap_en_lits,
            dst_clk,
            clock_ratio,
        } => {
            let mut probes = vec![
                HarnessProbe {
                    name: "cdcprobe_pay".into(),
                    bits: payload_bits.clone(),
                },
                HarnessProbe {
                    name: "cdcprobe_en".into(),
                    bits: cap_en_lits.iter().map(|&(b, _)| b).collect(),
                },
                HarnessProbe {
                    name: "cdcprobe_clk".into(),
                    bits: vec![dst_clk.bit_id],
                },
            ];
            if let Some((src_clk, _, _)) = clock_ratio {
                probes.push(HarnessProbe {
                    name: "cdcprobe_sclk".into(),
                    bits: vec![src_clk.bit_id],
                });
            }
            probes
        }
        ObligationSpec::Fifo {
            wgray_bits,
            rgray_bits,
            ..
        } => vec![
            HarnessProbe {
                name: "cdcprobe_w".into(),
                bits: wgray_bits.clone(),
            },
            HarnessProbe {
                name: "cdcprobe_r".into(),
                bits: rgray_bits.clone(),
            },
        ],
        ObligationSpec::Pulse {
            dst_bit,
            src_clk,
            dst_clk,
            ..
        } => vec![
            HarnessProbe {
                name: "cdcprobe_dst".into(),
                bits: vec![*dst_bit],
            },
            HarnessProbe {
                name: "cdcprobe_sclk".into(),
                bits: vec![src_clk.bit_id],
            },
            HarnessProbe {
                name: "cdcprobe_dclk".into(),
                bits: vec![dst_clk.bit_id],
            },
        ],
    }
}

/// Build probes and render `harness.sv`, tying off `Data`, `Reset`, and `Clock` port bits absent from `active_bits`.
pub fn build_obligation_harness_for_cone(
    nl: &Netlist,
    setup: &SetupResult,
    obl: &FormalObligation,
    active_bits: Option<&HashSet<BitId>>,
    min_reset_edges: u32,
    common_reset: bool,
) -> (Vec<HarnessProbe>, String) {
    let mut ports = build_harness_ports(nl, setup);
    if let Some(active) = active_bits {
        let pulse_pin = match &obl.spec {
            ObligationSpec::Pulse {
                src_input_port,
                src_input_bit,
                ..
            } => Some((src_input_port.as_str(), *src_input_bit)),
            _ => None,
        };
        for hp in &mut ports {
            if !hp.is_input {
                continue;
            }
            let Some(&pidx) = nl.port_by_name.get(&hp.name) else {
                continue;
            };
            let nl_port = &nl.ports[pidx];
            match &mut hp.role {
                PortRole::Data { bit_const, .. } => {
                    for (b, &bid) in nl_port.bits.iter().enumerate() {
                        let is_pulse_pin = pulse_pin == Some((hp.name.as_str(), b));
                        if bit_const.get(b).copied().flatten().is_none()
                            && !is_pulse_pin
                            && !active.contains(&bid)
                        {
                            if let Some(slot) = bit_const.get_mut(b) {
                                *slot = Some(false);
                            }
                        }
                    }
                }
                PortRole::Reset { bit_inactive, .. } => {
                    for (b, &bid) in nl_port.bits.iter().enumerate() {
                        if !bid.is_const() && !active.contains(&bid) {
                            if let Some(slot) = bit_inactive.get_mut(b) {
                                *slot = true;
                            }
                        }
                    }
                }
                PortRole::Clock { .. } => {}
            }
        }
        prune_inactive_clocks(nl, &mut ports, active);
    }
    let probes = obligation_probes(&obl.spec);
    let mut decls = String::new();
    let mut seq = String::new();
    let mut props = String::new();

    match &obl.spec {
        ObligationSpec::Gray { bus_bits } => {
            let w = bus_bits.len();
            let _ = writeln!(decls, "  reg {} p0_q = {};", range(w), zeros(w));
            let _ = writeln!(decls, "  wire {} gdiff = cdcprobe_0 ^ p0_q;", range(w));
            let _ = writeln!(seq, "    p0_q <= cdcprobe_0;");
            let _ = writeln!(props, "    if (armed) begin");
            let _ = writeln!(
                props,
                "      assert ((gdiff & (gdiff - {w}'d1)) == {});",
                zeros(w)
            );
            let _ = writeln!(props, "      cover (cdcprobe_0 != p0_q);");
            let _ = writeln!(props, "    end");
        }
        ObligationSpec::Reconvergence {
            lane_src_bits,
            dst_clk,
        } => {
            let m = lane_src_bits.len();
            let _ = writeln!(decls, "  reg {} sp = {};", range(m), zeros(m));
            let _ = writeln!(decls, "  reg dclk_q = 1'b0;");
            let _ = writeln!(
                decls,
                "  wire dst_rose = {};",
                clk_edge_expr("cdcprobe_clk[0]", "dclk_q", dst_clk.edge)
            );
            let _ = writeln!(decls, "  (* anyseq *) reg {} meta_sel;", range(m));
            let _ = writeln!(
                decls,
                "  wire {} s1m = cdcprobe_0 ^ ((cdcprobe_0 ^ sp) & meta_sel);",
                range(m)
            );
            let _ = writeln!(seq, "    sp <= cdcprobe_0;");
            let _ = writeln!(seq, "    dclk_q <= cdcprobe_clk[0];");
            let _ = writeln!(props, "    if (armed && dst_rose) begin");
            let _ = writeln!(props, "      assert (s1m == cdcprobe_0 || s1m == sp);");
            let _ = writeln!(props, "      cover (cdcprobe_0 != sp);");
            let _ = writeln!(props, "    end");
        }
        ObligationSpec::PayloadStability {
            payload_bits,
            cap_en_lits,
            dst_clk,
            clock_ratio,
        } => {
            let w = payload_bits.len();
            let en_terms: Vec<String> = cap_en_lits
                .iter()
                .enumerate()
                .map(|(i, &(_, hi))| {
                    if hi {
                        format!("cdcprobe_en[{i}]")
                    } else {
                        format!("~cdcprobe_en[{i}]")
                    }
                })
                .collect();
            let _ = writeln!(decls, "  reg {} pay_q = {};", range(w), zeros(w));
            let _ = writeln!(decls, "  reg dclk_q = 1'b0;");
            let _ = writeln!(decls, "  reg cap_now_q = 1'b0;");
            let _ = writeln!(
                decls,
                "  wire dst_rose = {};",
                clk_edge_expr("cdcprobe_clk[0]", "dclk_q", dst_clk.edge)
            );
            let _ = writeln!(decls, "  wire cap_en = {};", en_terms.join(" & "));
            let _ = writeln!(decls, "  wire cap_now = armed && dst_rose && cap_en;");
            let _ = writeln!(seq, "    pay_q <= cdcprobe_pay;");
            let _ = writeln!(seq, "    dclk_q <= cdcprobe_clk[0];");
            let _ = writeln!(seq, "    cap_now_q <= cap_now;");
            if let Some((src_clk, max_s, max_d)) = clock_ratio {
                let _ = writeln!(decls, "  reg sclk_q = 1'b0;");
                let _ = writeln!(decls, "  reg [4:0] src_run = 5'd0, dst_run = 5'd0;");
                let _ = writeln!(
                    decls,
                    "  wire src_rose = {};",
                    clk_edge_expr("cdcprobe_sclk[0]", "sclk_q", src_clk.edge)
                );
                let _ = writeln!(seq, "    sclk_q <= cdcprobe_sclk[0];");
                let _ = writeln!(
                    seq,
                    "    if (!armed) begin src_run <= 5'd0; dst_run <= 5'd0; end else begin"
                );
                let _ = writeln!(
                    seq,
                    "      if (dst_rose) src_run <= src_rose ? 5'd1 : 5'd0; else if (src_rose && src_run != 5'h1F) src_run <= src_run + 5'd1;"
                );
                let _ = writeln!(
                    seq,
                    "      if (src_rose) dst_run <= dst_rose ? 5'd1 : 5'd0; else if (dst_rose && dst_run != 5'h1F) dst_run <= dst_run + 5'd1;"
                );
                let _ = writeln!(seq, "    end");
                let _ = writeln!(props, "    if (armed) begin");
                let _ = writeln!(
                    props,
                    "      assume ((cdcprobe_sclk[0] != sclk_q) || (cdcprobe_clk[0] != dclk_q));"
                );
                if let Some(ms) = max_s {
                    let _ = writeln!(
                        props,
                        "      if (src_run >= 5'd{ms} && src_rose) assume (dst_rose);"
                    );
                }
                if let Some(md) = max_d {
                    let _ = writeln!(
                        props,
                        "      if (dst_run >= 5'd{md} && dst_rose) assume (src_rose);"
                    );
                }
                let _ = writeln!(props, "    end");
            }
            let _ = writeln!(props, "    if (armed && (cap_now || cap_now_q)) begin");
            let _ = writeln!(props, "      assert (cdcprobe_pay == pay_q);");
            let _ = writeln!(props, "    end");
            let _ = writeln!(props, "    if (armed) cover (cap_now);");
        }
        ObligationSpec::Fifo {
            wgray_bits,
            max_occupancy,
            johnson,
            ..
        } => {
            let p = wgray_bits.len();
            if *johnson {
                let bw = (usize::BITS - (4 * p).leading_zeros()) as usize;
                let pop_expr = |probe: &str| -> String {
                    let terms: Vec<String> = (0..p)
                        .map(|i| format!("{{{}'b0, {probe}[{i}]}}", bw - 1))
                        .collect();
                    format!("({})", terms.join(" + "))
                };
                let _ = writeln!(decls, "  wire {} wpop = {};", range(bw), pop_expr("cdcprobe_w"));
                let _ = writeln!(decls, "  wire {} rpop = {};", range(bw), pop_expr("cdcprobe_r"));
                let _ = writeln!(
                    decls,
                    "  wire {} wbin = cdcprobe_w[{}] ? ({bw}'d{} - wpop) : wpop;",
                    range(bw),
                    p - 1,
                    2 * p
                );
                let _ = writeln!(
                    decls,
                    "  wire {} rbin = cdcprobe_r[{}] ? ({bw}'d{} - rpop) : rpop;",
                    range(bw),
                    p - 1,
                    2 * p
                );
                let _ = writeln!(
                    decls,
                    "  wire {} occ = (wbin >= rbin) ? (wbin - rbin) : (wbin + {bw}'d{} - rbin);",
                    range(bw),
                    2 * p
                );
                let _ = writeln!(props, "    if (armed) begin");
                if let Some(max_occ) = max_occupancy {
                    let _ = writeln!(props, "      assert (occ <= {bw}'d{max_occ});");
                    let _ = writeln!(props, "      cover (occ != {});", zeros(bw));
                } else {
                    let _ = writeln!(props, "      cover (1'b0);");
                }
                let _ = writeln!(props, "    end");
            } else {
                let g2b = |probe: &str| -> String {
                    let terms: Vec<String> = (0..p)
                        .rev()
                        .map(|i| format!("(^{probe}[{}:{i}])", p - 1))
                        .collect();
                    format!("{{{}}}", terms.join(", "))
                };
                let _ = writeln!(decls, "  wire {} wbin = {};", range(p), g2b("cdcprobe_w"));
                let _ = writeln!(decls, "  wire {} rbin = {};", range(p), g2b("cdcprobe_r"));
                let _ = writeln!(decls, "  wire {} occ = wbin - rbin;", range(p));
                let _ = writeln!(props, "    if (armed) begin");
                if let Some(max_occ) = max_occupancy {
                    let _ = writeln!(props, "      assert (occ <= {p}'d{max_occ});");
                    let _ = writeln!(props, "      cover (occ != {});", zeros(p));
                } else {
                    let _ = writeln!(props, "      cover (1'b0);");
                }
                let _ = writeln!(props, "    end");
            }
        }
        ObligationSpec::Pulse {
            src_input_port,
            src_input_bit,
            src_clk,
            dst_clk,
            max_src_per_dst,
            max_dst_per_src,
            max_dst_latency,
            ..
        } => {
            let src_idx = ports
                .iter()
                .position(|p| p.name == *src_input_port)
                .unwrap_or(0);
            let src_local = port_local_ident(src_idx, src_input_port);
            emit_pulse_harness(
                &mut decls,
                &mut seq,
                &mut props,
                &src_local,
                *src_input_bit,
                *src_clk,
                *dst_clk,
                *max_src_per_dst,
                *max_dst_per_src,
                *max_dst_latency,
            );
        }
    }

    let arm_rule = spec_arm_rule(nl, setup, &obl.spec);
    let spec = HarnessSpec {
        top: nl.top_module.clone(),
        ports,
        probes: probes.clone(),
        arm_rule,
        min_reset_edges,
        common_reset,
    };
    let sv = harness_sv(&spec, &decls, &seq, &props);
    (probes, sv)
}

pub fn build_obligation_harness(
    nl: &Netlist,
    setup: &SetupResult,
    obl: &FormalObligation,
) -> (Vec<HarnessProbe>, String) {
    build_obligation_harness_for_cone(nl, setup, obl, None, LOCAL_RESET_EDGES, false)
}

#[allow(clippy::too_many_arguments)]
fn emit_pulse_harness(
    decls: &mut String,
    seq: &mut String,
    props: &mut String,
    src_input_port: &str,
    src_input_bit: usize,
    src_clk: ClockPinProbe,
    dst_clk: ClockPinProbe,
    max_src_per_dst: Option<u32>,
    max_dst_per_src: Option<u32>,
    max_dst_latency: u32,
) {
    let lat = max_dst_latency.max(4);
    let cw = (u32::BITS - lat.saturating_add(1).leading_zeros()).max(5);
    let cw_hi = cw - 1;
    let cw_max = format!("{{{cw}{{1'b1}}}}");
    let src_hold = max_src_per_dst.map_or(16, |m| (m + 2).min(16));
    let dst_clear = lat.min(12);
    let _ = writeln!(
        decls,
        "  reg sclk_q = 1'b0, dclk_q = 1'b0, dst_prev = 1'b0;"
    );
    let _ = writeln!(decls, "  reg pending = 1'b0;");
    let _ = writeln!(decls, "  reg [4:0] src_run = 5'd0, dst_run = 5'd0;");
    let _ = writeln!(decls, "  reg [4:0] cool_src = 5'h1F;");
    let _ = writeln!(
        decls,
        "  reg [{cw_hi}:0] wait_dst = {cw}'d0, cool_dst = {cw_max};"
    );
    let _ = writeln!(
        decls,
        "  wire src_rose = {};",
        clk_edge_expr("cdcprobe_sclk[0]", "sclk_q", src_clk.edge)
    );
    let _ = writeln!(
        decls,
        "  wire dst_rose = {};",
        clk_edge_expr("cdcprobe_dclk[0]", "dclk_q", dst_clk.edge)
    );
    let _ = writeln!(decls, "  wire ev_pin = {src_input_port}[{src_input_bit}];");
    let _ = writeln!(
        decls,
        "  wire dst_pulse = armed && cdcprobe_dst[0] && !dst_prev;"
    );
    let _ = writeln!(
        decls,
        "  wire can_launch = armed && !pending && (cool_src >= 5'd{src_hold}) && (cool_dst >= {cw}'d{dst_clear});"
    );

    let _ = writeln!(seq, "    sclk_q <= cdcprobe_sclk[0];");
    let _ = writeln!(seq, "    dclk_q <= cdcprobe_dclk[0];");
    let _ = writeln!(seq, "    dst_prev <= cdcprobe_dst[0];");
    let _ = writeln!(seq, "    if (!armed) begin");
    let _ = writeln!(seq, "      src_run <= 5'd0; dst_run <= 5'd0;");
    let _ = writeln!(seq, "      pending <= 1'b0; wait_dst <= {cw}'d0;");
    let _ = writeln!(seq, "      cool_src <= 5'h1F; cool_dst <= {cw_max};");
    let _ = writeln!(seq, "    end else begin");
    let _ = writeln!(
        seq,
        "      if (dst_rose) src_run <= src_rose ? 5'd1 : 5'd0; else if (src_rose && src_run != 5'h1F) src_run <= src_run + 5'd1;"
    );
    let _ = writeln!(
        seq,
        "      if (src_rose) dst_run <= dst_rose ? 5'd1 : 5'd0; else if (dst_rose && dst_run != 5'h1F) dst_run <= dst_run + 5'd1;"
    );
    let _ = writeln!(seq, "      if (dst_pulse) begin");
    let _ = writeln!(seq, "        pending <= 1'b0; wait_dst <= {cw}'d0;");
    let _ = writeln!(
        seq,
        "      end else if (src_rose && can_launch && ev_pin) begin"
    );
    let _ = writeln!(seq, "        pending <= 1'b1; wait_dst <= {cw}'d0;");
    let _ = writeln!(seq, "        cool_src <= 5'd0; cool_dst <= {cw}'d0;");
    let _ = writeln!(
        seq,
        "      end else if (pending && dst_rose && wait_dst != {cw_max}) begin"
    );
    let _ = writeln!(seq, "        wait_dst <= wait_dst + {cw}'d1;");
    let _ = writeln!(seq, "      end");
    let _ = writeln!(seq, "      if (!(src_rose && can_launch && ev_pin)) begin");
    let _ = writeln!(
        seq,
        "        if (src_rose && cool_src != 5'h1F) cool_src <= cool_src + 5'd1;"
    );
    let _ = writeln!(
        seq,
        "        if (dst_rose && (cool_src >= 5'd{src_hold}) && cool_dst != {cw_max}) cool_dst <= cool_dst + {cw}'d1;"
    );
    let _ = writeln!(seq, "      end");
    let _ = writeln!(seq, "    end");

    let _ = writeln!(props, "    if (step == 0) assume (ev_pin == 1'b0);");
    let _ = writeln!(
        props,
        "    if (!armed && src_rose) assume (ev_pin == 1'b0);"
    );
    let _ = writeln!(props, "    if (armed) begin");
    let _ = writeln!(
        props,
        "      assume ((cdcprobe_sclk[0] != sclk_q) || (cdcprobe_dclk[0] != dclk_q));"
    );
    if let Some(ms) = max_src_per_dst {
        let _ = writeln!(
            props,
            "      if (src_run >= 5'd{ms} && src_rose) assume (dst_rose);"
        );
    }
    if let Some(md) = max_dst_per_src {
        let _ = writeln!(
            props,
            "      if (dst_run >= 5'd{md} && dst_rose) assume (src_rose);"
        );
    }
    let _ = writeln!(
        props,
        "      if (src_rose && !can_launch) assume (ev_pin == 1'b0);"
    );
    let _ = writeln!(props, "      assert (wait_dst < {cw}'d{lat});");
    let _ = writeln!(props, "      cover (dst_pulse);");
    let _ = writeln!(props, "    end");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutMode {
    Full,
    SeqHops(usize),
    /// Sound Gray-counter over-approximation: keeps hop-0 Gray flops + hop-1 self-loop counter
    /// flops, cutting external flops and external 1-bit step controls (`EN`, hold-mux `S`, or
    /// zero-extended `{0..0, inc}` increment bit) into shared `$anyseq` wires.
    GrayCounter,
    /// Sound dual-clock FIFO pointer over-approximation: keeps write/read Gray+binary counter
    /// flops and their cross-domain pointer synchronizer chains, cutting external environment
    /// flops and external conjunction-guarded push/pop request wires into `$anyseq`.
    FifoPointers {
        w_len: usize,
    },
}

pub fn default_cut_mode(spec: &ObligationSpec) -> CutMode {
    match spec {
        ObligationSpec::Gray { .. } => CutMode::GrayCounter,
        ObligationSpec::Fifo { wgray_bits, .. } => CutMode::FifoPointers {
            w_len: wgray_bits.len(),
        },
        _ => CutMode::SeqHops(3),
    }
}

struct CutCone {
    cell_hop: HashMap<CellId, usize>,
    bit_hop: HashMap<BitId, usize>,
    cut_flops: HashSet<CellId>,
    step_cut_bits: HashSet<BitId>,
}

fn comb_reaches_any(nl: &Netlist, starts: &[BitId], targets: &HashSet<BitId>) -> bool {
    let mut q: VecDeque<BitId> = starts.iter().copied().filter(|b| !b.is_const()).collect();
    let mut seen: HashSet<BitId> = q.iter().copied().collect();
    while let Some(cur) = q.pop_front() {
        if targets.contains(&cur) {
            return true;
        }
        if let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) {
            let c = nl.cell(cell_id);
            if c.kind.is_combinational() && seen.len() < 2048 {
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        if !ib.is_const() && seen.insert(ib) {
                            q.push_back(ib);
                        }
                    }
                }
            }
        }
    }
    false
}

fn collect_counter_flops(nl: &Netlist, root_bits: &[u32]) -> HashSet<CellId> {
    let mut fcnt = HashSet::new();
    let mut d_starts = Vec::new();
    let mut q0: VecDeque<BitId> = root_bits
        .iter()
        .map(|&b| BitId(b))
        .filter(|b| !b.is_const())
        .collect();
    let mut seen0: HashSet<BitId> = q0.iter().copied().collect();
    while let Some(cur) = q0.pop_front() {
        if let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) {
            let c = nl.cell(cell_id);
            if c.kind.is_flop() {
                if fcnt.insert(cell_id) {
                    if let Some(ref ff) = c.ff_info {
                        d_starts.extend(ff.d_bits.iter().copied());
                    }
                }
            } else if c.kind.is_combinational() && seen0.len() < 512 {
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        if !ib.is_const() && seen0.insert(ib) {
                            q0.push_back(ib);
                        }
                    }
                }
            }
        }
    }
    let mut q: VecDeque<BitId> = d_starts.into_iter().filter(|b| !b.is_const()).collect();
    let mut seen: HashSet<BitId> = q.iter().copied().collect();
    let mut cand_f1 = HashSet::new();
    while let Some(cur) = q.pop_front() {
        if let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) {
            let c = nl.cell(cell_id);
            if c.kind.is_flop() {
                cand_f1.insert(cell_id);
            } else if c.kind.is_combinational() && seen.len() < 2048 {
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        if !ib.is_const() && seen.insert(ib) {
                            q.push_back(ib);
                        }
                    }
                }
            }
        }
    }
    for cid in cand_f1 {
        if let Some(ref ff) = nl.cell(cid).ff_info {
            let q_set: HashSet<BitId> = ff.q_bits.iter().copied().collect();
            if comb_reaches_any(nl, &ff.d_bits, &q_set) {
                fcnt.insert(cid);
            }
        }
    }
    fcnt
}

fn find_gray_counter_scope(nl: &Netlist, root_bits: &[u32]) -> (HashSet<CellId>, HashSet<BitId>) {
    let fcnt = collect_counter_flops(nl, root_bits);
    let fcnt_q: HashSet<BitId> = fcnt
        .iter()
        .filter_map(|&cid| nl.cell(cid).ff_info.as_ref())
        .flat_map(|ff| ff.q_bits.iter().copied())
        .collect();
    let mut step_cuts = HashSet::new();
    let mut comb_q = VecDeque::new();
    let mut comb_seen = HashSet::new();
    for &cid in &fcnt {
        if let Some(ref ff) = nl.cell(cid).ff_info {
            if let Some(eb) = ff.en_bit.filter(|b| !b.is_const() && !fcnt_q.contains(b)) {
                step_cuts.insert(eb);
            }
            for &db in &ff.d_bits {
                if !db.is_const() && comb_seen.insert(db) {
                    comb_q.push_back(db);
                }
            }
        }
    }
    while let Some(cur) = comb_q.pop_front() {
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let c = nl.cell(cell_id);
        if !c.kind.is_combinational() {
            continue;
        }
        if c.kind == CellKind::Mux {
            let a_self = c
                .input_bits("A")
                .is_some_and(|v| !v.is_empty() && v.iter().all(|b| fcnt_q.contains(b)));
            let b_self = c
                .input_bits("B")
                .is_some_and(|v| !v.is_empty() && v.iter().all(|b| fcnt_q.contains(b)));
            if a_self || b_self {
                if let Some(&sb) = c.input_bits("S").and_then(|s| s.first()) {
                    if !sb.is_const() && !fcnt_q.contains(&sb) {
                        step_cuts.insert(sb);
                    }
                }
            }
        } else if c.type_name == "$add" {
            for pin in ["A", "B"] {
                if let Some(op) = c.input_bits(pin) {
                    if op.len() >= 2
                        && op[1..].iter().all(|&b| b == BitId::CONST_0)
                        && !op[0].is_const()
                        && !fcnt_q.contains(&op[0])
                    {
                        step_cuts.insert(op[0]);
                    }
                }
            }
        }
        if comb_seen.len() < 2048 {
            for (_, ins) in &c.inputs {
                for &ib in ins {
                    if !ib.is_const() && !step_cuts.contains(&ib) && comb_seen.insert(ib) {
                        comb_q.push_back(ib);
                    }
                }
            }
        }
    }
    (fcnt, step_cuts)
}

fn conjunction_operands(c: &crate::ir::netlist::Cell) -> Option<(BitId, BitId)> {
    if c.type_name == "$and" || c.type_name == "$logic_and" {
        let a = c.input_bits("A")?;
        let b = c.input_bits("B")?;
        if a.len() == 1 && b.len() == 1 {
            return Some((a[0], b[0]));
        }
    } else if c.kind == CellKind::Mux {
        let a = c.input_bits("A")?;
        let b = c.input_bits("B")?;
        let s = c.input_bits("S")?;
        if a.len() == 1 && b.len() == 1 && s.len() == 1 {
            if a[0] == BitId::CONST_0 {
                return Some((s[0], b[0]));
            }
            if b[0] == BitId::CONST_0 {
                return Some((s[0], a[0]));
            }
        }
    }
    None
}

fn is_pure_internal_bit(
    nl: &Netlist,
    root: BitId,
    internal_leaves: &HashSet<BitId>,
    cache: &mut HashMap<BitId, bool>,
) -> bool {
    if root.is_const() || internal_leaves.contains(&root) {
        return true;
    }
    if let Some(&ans) = cache.get(&root) {
        return ans;
    }
    let mut q = VecDeque::from([root]);
    let mut seen = HashSet::from([root]);
    let mut pure = true;
    while let Some(cur) = q.pop_front() {
        if cur.is_const() || internal_leaves.contains(&cur) {
            continue;
        }
        if let Some(&cached) = cache.get(&cur) {
            if !cached {
                pure = false;
                break;
            }
            continue;
        }
        match nl.driver_of(cur) {
            None | Some(BitDriver::Port { .. }) => {
                pure = false;
                break;
            }
            Some(BitDriver::CellOut { cell_id, .. }) => {
                let c = nl.cell(cell_id);
                if !c.kind.is_combinational() || seen.len() >= 2048 {
                    pure = false;
                    break;
                }
                for (_, ins) in &c.inputs {
                    for &ib in ins {
                        if !ib.is_const() && !internal_leaves.contains(&ib) && seen.insert(ib) {
                            q.push_back(ib);
                        }
                    }
                }
            }
        }
    }
    cache.insert(root, pure);
    pure
}

fn is_conj_with_pure_branch(
    nl: &Netlist,
    bit: BitId,
    internal_leaves: &HashSet<BitId>,
    cache: &mut HashMap<BitId, bool>,
) -> bool {
    let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(bit) else {
        return false;
    };
    let Some((a, b)) = conjunction_operands(nl.cell(cell_id)) else {
        return false;
    };
    is_pure_internal_bit(nl, a, internal_leaves, cache)
        || is_pure_internal_bit(nl, b, internal_leaves, cache)
}

fn find_fifo_pointer_scope(
    nl: &Netlist,
    setup: &SetupResult,
    protected_flops: &HashSet<CellId>,
    wgray_bits: &[u32],
    rgray_bits: &[u32],
) -> (HashSet<CellId>, HashSet<BitId>) {
    let mut f_fifo = collect_counter_flops(nl, wgray_bits);
    f_fifo.extend(collect_counter_flops(nl, rgray_bits));

    let mut non_data_ports = HashSet::new();
    for hp in build_harness_ports(nl, setup) {
        if hp.is_input && matches!(hp.role, PortRole::Clock { .. } | PortRole::Reset { .. }) {
            if let Some(&pidx) = nl.port_by_name.get(&hp.name) {
                non_data_ports.extend(nl.ports[pidx].bits.iter().copied());
            }
        }
    }

    // Forward fixed-point closure (up to 4 stages): include cross-domain pointer synchronizer
    // chains driven solely by `f_fifo` (+ clock/reset ports & constants).
    for _ in 0..4 {
        let mut cand_flops = HashSet::new();
        let mut fq: VecDeque<BitId> = f_fifo
            .iter()
            .filter_map(|&cid| nl.cell(cid).ff_info.as_ref())
            .flat_map(|ff| ff.q_bits.iter().copied())
            .filter(|b| !b.is_const())
            .collect();
        let mut fseen: HashSet<BitId> = fq.iter().copied().collect();
        while let Some(cur) = fq.pop_front() {
            for sink in nl.sinks_of(cur) {
                let sc = nl.cell(sink.cell_id);
                if sc.kind.is_flop() {
                    if !f_fifo.contains(&sink.cell_id) && !protected_flops.contains(&sink.cell_id) {
                        cand_flops.insert(sink.cell_id);
                    }
                } else if sc.kind.is_combinational() && fseen.len() < 1024 {
                    for (_, outs) in &sc.outputs {
                        for &ob in outs {
                            if !ob.is_const() && fseen.insert(ob) {
                                fq.push_back(ob);
                            }
                        }
                    }
                }
            }
        }

        let mut added = false;
        for cid in cand_flops {
            let Some(ref ff) = nl.cell(cid).ff_info else {
                continue;
            };
            let mut q: VecDeque<BitId> = ff
                .d_bits
                .iter()
                .copied()
                .chain(ff.en_bit)
                .filter(|b| !b.is_const())
                .collect();
            let mut seen: HashSet<BitId> = q.iter().copied().collect();
            let mut drv_flops = HashSet::new();
            let mut bad_leaf = false;
            while let Some(cur) = q.pop_front() {
                if non_data_ports.contains(&cur) {
                    continue;
                }
                match nl.driver_of(cur) {
                    None | Some(BitDriver::Port { .. }) => {
                        bad_leaf = true;
                        break;
                    }
                    Some(BitDriver::CellOut { cell_id, .. }) => {
                        let dc = nl.cell(cell_id);
                        if dc.kind.is_flop() {
                            if !protected_flops.contains(&cell_id) {
                                drv_flops.insert(cell_id);
                            }
                        } else if dc.kind.is_combinational() && seen.len() < 1024 {
                            for (_, ins) in &dc.inputs {
                                for &ib in ins {
                                    if !ib.is_const() && seen.insert(ib) {
                                        q.push_back(ib);
                                    }
                                }
                            }
                        } else {
                            bad_leaf = true;
                            break;
                        }
                    }
                }
            }
            if !bad_leaf && !drv_flops.is_empty() && drv_flops.iter().all(|df| f_fifo.contains(df))
            {
                f_fifo.insert(cid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    let fifo_q: HashSet<BitId> = f_fifo
        .iter()
        .filter_map(|&cid| nl.cell(cid).ff_info.as_ref())
        .flat_map(|ff| ff.q_bits.iter().copied())
        .collect();
    let mut internal_leaves: HashSet<BitId> = fifo_q.clone();
    internal_leaves.extend(non_data_ports);
    for &pf in protected_flops {
        if let Some(ref ff) = nl.cell(pf).ff_info {
            internal_leaves.extend(ff.q_bits.iter().copied());
        }
    }

    let mut pure_cache: HashMap<BitId, bool> = HashMap::new();
    let mut step_cuts = HashSet::new();
    let mut comb_q = VecDeque::new();
    let mut comb_seen = HashSet::new();

    for &cid in &f_fifo {
        if let Some(ref ff) = nl.cell(cid).ff_info {
            if let Some(eb) = ff.en_bit.filter(|b| !b.is_const()) {
                if !is_pure_internal_bit(nl, eb, &internal_leaves, &mut pure_cache)
                    && !is_conj_with_pure_branch(nl, eb, &internal_leaves, &mut pure_cache)
                {
                    step_cuts.insert(eb);
                } else if comb_seen.insert(eb) {
                    comb_q.push_back(eb);
                }
            }
            for &db in &ff.d_bits {
                if !db.is_const() && comb_seen.insert(db) {
                    comb_q.push_back(db);
                }
            }
        }
    }

    while let Some(cur) = comb_q.pop_front() {
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        let c = nl.cell(cell_id);
        if !c.kind.is_combinational() {
            continue;
        }
        if let Some((a, b)) = conjunction_operands(c) {
            let pa = is_pure_internal_bit(nl, a, &internal_leaves, &mut pure_cache);
            let pb = is_pure_internal_bit(nl, b, &internal_leaves, &mut pure_cache);
            if pa && !pb && !is_conj_with_pure_branch(nl, b, &internal_leaves, &mut pure_cache) {
                step_cuts.insert(b);
            }
            if pb && !pa && !is_conj_with_pure_branch(nl, a, &internal_leaves, &mut pure_cache) {
                step_cuts.insert(a);
            }
        }
        if c.kind == CellKind::Mux {
            let a_self = c
                .input_bits("A")
                .is_some_and(|v| !v.is_empty() && v.iter().all(|b| fifo_q.contains(b)));
            let b_self = c
                .input_bits("B")
                .is_some_and(|v| !v.is_empty() && v.iter().all(|b| fifo_q.contains(b)));
            if a_self || b_self {
                if let Some(&sb) = c.input_bits("S").and_then(|s| s.first()) {
                    if !sb.is_const()
                        && !is_pure_internal_bit(nl, sb, &internal_leaves, &mut pure_cache)
                        && !is_conj_with_pure_branch(nl, sb, &internal_leaves, &mut pure_cache)
                    {
                        step_cuts.insert(sb);
                    }
                }
            }
        } else if c.type_name == "$add" {
            for pin in ["A", "B"] {
                if let Some(op) = c.input_bits(pin) {
                    if op.len() >= 2
                        && op[1..].iter().all(|&b| b == BitId::CONST_0)
                        && !op[0].is_const()
                        && !is_pure_internal_bit(nl, op[0], &internal_leaves, &mut pure_cache)
                        && !is_conj_with_pure_branch(nl, op[0], &internal_leaves, &mut pure_cache)
                    {
                        step_cuts.insert(op[0]);
                    }
                }
            }
        }
        if comb_seen.len() < 2048 {
            for (_, ins) in &c.inputs {
                for &ib in ins {
                    if !ib.is_const() && !step_cuts.contains(&ib) && comb_seen.insert(ib) {
                        comb_q.push_back(ib);
                    }
                }
            }
        }
    }
    (f_fifo, step_cuts)
}

fn can_soundly_cut_flop(cell: &crate::ir::netlist::Cell) -> bool {
    match cell.kind {
        CellKind::Dff
        | CellKind::Dffe
        | CellKind::Adff
        | CellKind::Adffe
        | CellKind::Sdff
        | CellKind::Sdffe
        | CellKind::Sdffce => cell
            .inputs
            .iter()
            .all(|(p, _)| matches!(p.as_str(), "D" | "CLK" | "EN" | "SRST" | "ARST")),
        // `yosys-slang` lowers async-reset flops to `$aldff`/`$aldffe` with constant `AD` reset values.
        // Cutting `D` is sound iff every `AD` bit is a constant (`'0'`/`'1'`, zero upstream drivers).
        CellKind::Aldff | CellKind::Aldffe => {
            cell.inputs
                .iter()
                .all(|(p, _)| matches!(p.as_str(), "D" | "CLK" | "EN" | "ALOAD" | "AD"))
                && cell
                    .input_bits("AD")
                    .is_some_and(|ad| !ad.is_empty() && ad.iter().all(|b| b.is_const()))
        }
        _ => false,
    }
}

fn build_memid_peers(nl: &Netlist) -> HashMap<&str, Vec<CellId>> {
    let mut map: HashMap<&str, Vec<CellId>> = HashMap::new();
    for cell in &nl.cells {
        if cell.kind.is_memory() {
            if let Some(mid) = cell.parameters.get("MEMID").map(String::as_str) {
                if !mid.is_empty() {
                    map.entry(mid).or_default().push(cell.id);
                }
            }
        }
    }
    for list in map.values_mut() {
        list.sort_by_key(|&cid| {
            let c = nl.cell(cid);
            (
                c.type_name.as_str(),
                c.parameters
                    .get("PRIORITY")
                    .map(String::as_str)
                    .unwrap_or(""),
                c.parameters.get("ADDR").map(String::as_str).unwrap_or(""),
                c.parameters.get("INIT").map(String::as_str).unwrap_or(""),
                cid.0,
            )
        });
    }
    map
}

fn compute_cut_cone(
    nl: &Netlist,
    setup: &SetupResult,
    root_bits: &[u32],
    mode: CutMode,
    deadline: Option<Instant>,
) -> Option<CutCone> {
    if deadline.is_some_and(|dl| Instant::now() >= dl) {
        return None;
    }
    let memid_peers = build_memid_peers(nl);
    let protected_flops: HashSet<CellId> = setup
        .reset_tree
        .reset_sync_chains
        .iter()
        .flat_map(|c| c.stages.iter().copied())
        .collect();
    let (fcnt, mut step_cut_bits) = match mode {
        CutMode::GrayCounter => find_gray_counter_scope(nl, root_bits),
        CutMode::FifoPointers { w_len } => {
            let split = w_len.min(root_bits.len());
            find_fifo_pointer_scope(
                nl,
                setup,
                &protected_flops,
                &root_bits[..split],
                &root_bits[split..],
            )
        }
        _ => (HashSet::new(), HashSet::new()),
    };
    let root_set: HashSet<BitId> = root_bits.iter().map(|&b| BitId(b)).collect();
    step_cut_bits.retain(|b| !root_set.contains(b));

    let mut cell_hop: HashMap<CellId, usize> = HashMap::new();
    let mut bit_hop: HashMap<BitId, usize> = HashMap::new();
    let mut queue: VecDeque<(BitId, usize)> = VecDeque::new();
    for &b in root_bits {
        let bid = BitId(b);
        if !bid.is_const() && !step_cut_bits.contains(&bid) && !bit_hop.contains_key(&bid) {
            bit_hop.insert(bid, 0);
            queue.push_back((bid, 0));
        }
    }

    let mut cut_flops: HashSet<CellId> = HashSet::new();
    let mut step_iters = 0usize;
    while let Some((cur, hop)) = queue.pop_front() {
        step_iters += 1;
        if (step_iters & 255) == 0 && deadline.is_some_and(|dl| Instant::now() >= dl) {
            return None;
        }
        let Some(BitDriver::CellOut { cell_id, .. }) = nl.driver_of(cur) else {
            continue;
        };
        if cell_hop.get(&cell_id).is_some_and(|&prev| prev <= hop) {
            continue;
        }
        cell_hop.insert(cell_id, hop);
        let cell = nl.cell(cell_id);

        let should_cut_ff = can_soundly_cut_flop(cell)
            && !protected_flops.contains(&cell_id)
            && match mode {
                CutMode::Full => false,
                CutMode::SeqHops(max_h) => hop >= max_h,
                CutMode::GrayCounter | CutMode::FifoPointers { .. } => !fcnt.contains(&cell_id),
            };
        if should_cut_ff {
            cut_flops.insert(cell_id);
            if let Some(ref ff) = cell.ff_info {
                for cb in ff.clk_bit.into_iter().chain(ff.async_rst_bit) {
                    if !cb.is_const() && bit_hop.get(&cb).is_none_or(|&h| h > hop) {
                        bit_hop.insert(cb, hop);
                        queue.push_back((cb, hop));
                    }
                }
            }
            continue;
        }
        cut_flops.remove(&cell_id);

        let next_hop = if cell.kind.is_sequential() {
            hop + 1
        } else {
            hop
        };
        for (_, ins) in &cell.inputs {
            for &ib in ins {
                if !ib.is_const()
                    && !step_cut_bits.contains(&ib)
                    && bit_hop.get(&ib).is_none_or(|&h| h > next_hop)
                {
                    bit_hop.insert(ib, next_hop);
                    queue.push_back((ib, next_hop));
                }
            }
        }
        // Implicit split-memory dependency (`$memrd*` -> `$memwr*` / `$meminit*` / `$mem*` sharing `MEMID`).
        if cell.kind.is_memory() {
            if let Some(mid) = cell.parameters.get("MEMID").map(String::as_str) {
                if let Some(peers) = memid_peers.get(mid) {
                    for &peer_id in peers {
                        if peer_id == cell_id
                            || cell_hop.get(&peer_id).is_some_and(|&prev| prev <= next_hop)
                        {
                            continue;
                        }
                        cell_hop.insert(peer_id, next_hop);
                        for (_, ins) in &nl.cell(peer_id).inputs {
                            for &ib in ins {
                                if !ib.is_const()
                                    && !step_cut_bits.contains(&ib)
                                    && bit_hop.get(&ib).is_none_or(|&h| h > next_hop)
                                {
                                    bit_hop.insert(ib, next_hop);
                                    queue.push_back((ib, next_hop));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Some(CutCone {
        cell_hop,
        bit_hop,
        cut_flops,
        step_cut_bits,
    })
}

/// Produce a cone-pruned copy of `base_json` with `probes` wired as top-level outputs.
pub fn build_probed_netlist_json(
    base_json: &Value,
    nl: &Netlist,
    setup: &SetupResult,
    probes: &[HarnessProbe],
    cut_seq_hops: Option<usize>,
) -> Result<(Value, usize, HashSet<BitId>), String> {
    let mode = match cut_seq_hops {
        Some(h) => CutMode::SeqHops(h),
        None => CutMode::Full,
    };
    build_probed_netlist_json_mode(base_json, nl, setup, probes, mode)
}

pub fn build_probed_netlist_json_mode(
    base_json: &Value,
    nl: &Netlist,
    setup: &SetupResult,
    probes: &[HarnessProbe],
    mode: CutMode,
) -> Result<(Value, usize, HashSet<BitId>), String> {
    let mut root = base_json.clone();
    let m = root
        .get_mut("modules")
        .and_then(|v| v.get_mut(&nl.top_module))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("module `{}` missing in Yosys JSON", nl.top_module))?;

    let root_bits: Vec<u32> = probes.iter().flat_map(|p| p.bits.iter().copied()).collect();
    let cone = compute_cut_cone(nl, setup, &root_bits, mode, None)
        .ok_or_else(|| "cut cone computation aborted".to_string())?;
    let cell_hop = cone.cell_hop;
    let bit_hop = cone.bit_hop;
    let cut_flops = cone.cut_flops;
    let raw_step_cuts: HashSet<u64> = cone
        .step_cut_bits
        .iter()
        .filter_map(|&b| nl.yosys_bit_json(b).as_u64())
        .collect();
    let mut step_fresh_map: HashMap<u64, u32> = HashMap::new();

    let kept_names: HashMap<&str, CellId> = cell_hop
        .keys()
        .map(|&cid| (nl.cell(cid).name.as_str(), cid))
        .collect();
    let kept_flops = cell_hop
        .keys()
        .filter(|&&cid| nl.cell(cid).kind.is_flop())
        .count();

    let mut next_raw_bit: Option<u32> = nl
        .bit_raw_yosys
        .iter()
        .copied()
        .max()
        .map_or(Some(2), |m| m.max(1).checked_add(1));
    let mut alloc_raw = || -> Result<u32, String> {
        let id = next_raw_bit.ok_or_else(|| "Yosys raw bit ID space exhausted".to_string())?;
        next_raw_bit = id.checked_add(1);
        Ok(id)
    };
    let orig_cells = m
        .get("cells")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing `cells` object".to_string())?
        .clone();

    let mut new_cells = Map::with_capacity(kept_names.len() + cut_flops.len());
    for (cname, cval) in orig_cells {
        let Some(&cid) = kept_names.get(cname.as_str()) else {
            continue;
        };
        if !cut_flops.contains(&cid) {
            if raw_step_cuts.is_empty() {
                new_cells.insert(cname, cval);
                continue;
            }
            let mut cobj = cval.clone();
            let in_pins: HashSet<&str> = nl
                .cell(cid)
                .inputs
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            if let Some(conns) = cobj.get_mut("connections").and_then(Value::as_object_mut) {
                for (pin, arr_v) in conns.iter_mut() {
                    if !in_pins.contains(pin.as_str()) {
                        continue;
                    }
                    if let Some(arr) = arr_v.as_array_mut() {
                        for elem in arr.iter_mut() {
                            if let Some(raw_b) = elem.as_u64().filter(|r| raw_step_cuts.contains(r))
                            {
                                let fresh = if let Some(&cached) = step_fresh_map.get(&raw_b) {
                                    cached
                                } else {
                                    let f = alloc_raw()?;
                                    step_fresh_map.insert(raw_b, f);
                                    f
                                };
                                *elem = json!(fresh);
                            }
                        }
                    }
                }
            }
            new_cells.insert(cname, cobj);
            continue;
        }
        // Turn flop `cid` into a clock-accurate sequential cutpoint: replace `D` with `$anyseq`.
        let mut cobj = cval.clone();
        if let Some(conns) = cobj.get_mut("connections").and_then(Value::as_object_mut) {
            if let Some(d_arr) = conns.get("D").and_then(Value::as_array) {
                let w = d_arr.len().max(1);
                let mut fresh = Vec::with_capacity(w);
                for _ in 0..w {
                    fresh.push(json!(alloc_raw()?));
                }
                conns.insert("D".into(), Value::Array(fresh.clone()));
                if let Some(ff) = &nl.cell(cid).ff_info {
                    if conns.contains_key("EN") {
                        conns.insert(
                            "EN".into(),
                            json!([if ff.en_active_high { "1" } else { "0" }]),
                        );
                    }
                    if conns.contains_key("SRST") {
                        conns.insert(
                            "SRST".into(),
                            json!([if ff.sync_rst_active_high { "0" } else { "1" }]),
                        );
                    }
                }
                let width_bin = format!("{w:032b}");
                new_cells.insert(
                    format!("$cdc_cut_anyseq${}", cid.0),
                    json!({
                        "hide_name": 1,
                        "type": "$anyseq",
                        "parameters": { "WIDTH": width_bin },
                        "attributes": {},
                        "port_directions": { "Y": "output" },
                        "connections": { "Y": fresh }
                    }),
                );
            }
        }
        new_cells.insert(cname, cobj);
    }
    let mut step_sorted: Vec<(u64, u32)> = step_fresh_map.iter().map(|(&k, &v)| (k, v)).collect();
    step_sorted.sort_unstable_by_key(|&(orig, _)| orig);
    for (orig, fresh) in step_sorted {
        new_cells.insert(
            format!("$cdc_step_anyseq${orig}"),
            json!({
                "hide_name": 1,
                "type": "$anyseq",
                "parameters": { "WIDTH": format!("{:032b}", 1usize) },
                "attributes": {},
                "port_directions": { "Y": "output" },
                "connections": { "Y": [fresh] }
            }),
        );
    }
    let mut kept_memids: HashSet<String> = HashSet::new();
    for &cid in kept_names.values() {
        let c = nl.cell(cid);
        if c.kind.is_memory() {
            if let Some(mid) = c.parameters.get("MEMID") {
                kept_memids.insert(mid.trim_start_matches('\\').to_string());
            }
        }
    }
    if let Some(mems_obj) = m.get_mut("memories").and_then(Value::as_object_mut) {
        mems_obj.retain(|k, _| kept_memids.contains(k.trim_start_matches('\\')));
    }
    m.insert("cells".into(), Value::Object(new_cells));

    let map_probe_bit = |b: u32| -> Value {
        let v = nl.yosys_bit_json(BitId(b));
        if let Some(&f) = v.as_u64().and_then(|r| step_fresh_map.get(&r)) {
            json!(f)
        } else {
            v
        }
    };

    // Check for probe-name collisions against existing DUT ports and netnames before mutating.
    let has_json_name = |obj: &serde_json::Map<String, Value>, name: &str| -> bool {
        let escaped = format!("\\{name}");
        obj.contains_key(name) || obj.contains_key(&escaped)
    };
    {
        let ports_ro = m
            .get("ports")
            .and_then(Value::as_object)
            .ok_or_else(|| "missing `ports` object".to_string())?;
        let nets_ro = m.get("netnames").and_then(Value::as_object);
        for pr in probes {
            if has_json_name(ports_ro, &pr.name)
                || nets_ro.is_some_and(|no| has_json_name(no, &pr.name))
            {
                return Err(format!(
                    "formal probe name collision with existing DUT port or net `{}`",
                    pr.name
                ));
            }
        }
    }

    let ports_obj = m
        .get_mut("ports")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "missing `ports` object".to_string())?;
    for pr in probes {
        let raw_vec: Vec<Value> = pr.bits.iter().map(|&b| map_probe_bit(b)).collect();
        ports_obj.insert(
            pr.name.clone(),
            json!({
                "direction": "output",
                "bits": raw_vec
            }),
        );
    }
    if let Some(nets_obj) = m.get_mut("netnames").and_then(Value::as_object_mut) {
        for pr in probes {
            let raw_vec: Vec<Value> = pr.bits.iter().map(|&b| map_probe_bit(b)).collect();
            nets_obj.insert(
                pr.name.clone(),
                json!({
                    "hide_name": 0,
                    "bits": raw_vec,
                    "attributes": {}
                }),
            );
        }
    }

    let active_bits: HashSet<BitId> = bit_hop.into_keys().collect();
    Ok((root, kept_flops, active_bits))
}

/// Build a single combined full-cone cover harness for pure-observer obligations
/// (`Gray`, `Fifo`, `Reconvergence`, or `PayloadStability` without `clock_ratio`),
/// emitting labeled `cdc_cov_{idx}: cover (...);` statements so SBY checks every
/// distinct full-cone subgroup's non-vacuity in one pass.
pub fn build_batched_observer_cover_harness(
    base_json: &Value,
    nl: &Netlist,
    setup: &SetupResult,
    obls: &[&FormalObligation],
    min_reset_edges: u32,
    common_reset: bool,
) -> Result<Option<(Value, String)>, String> {
    if obls.is_empty()
        || obls.iter().any(|o| {
            matches!(
                o.spec,
                ObligationSpec::Pulse { .. }
                    | ObligationSpec::PayloadStability {
                        clock_ratio: Some(_),
                        ..
                    }
            )
        })
    {
        return Ok(None);
    }

    let mut probes = Vec::new();
    let mut decls = String::new();
    let mut seq = String::new();
    let mut props = String::new();

    for (j, obl) in obls.iter().enumerate() {
        match &obl.spec {
            ObligationSpec::Gray { bus_bits } => {
                let w = bus_bits.len();
                let pname = format!("cdcprobe_c{j}_p0");
                probes.push(HarnessProbe {
                    name: pname.clone(),
                    bits: bus_bits.clone(),
                });
                let _ = writeln!(decls, "  reg {} c{j}_q = {};", range(w), zeros(w));
                let _ = writeln!(seq, "    c{j}_q <= {pname};");
                let _ = writeln!(
                    props,
                    "    if (armed) cdc_cov_{j}: cover ({pname} != c{j}_q);"
                );
            }
            ObligationSpec::Reconvergence {
                lane_src_bits,
                dst_clk,
                ..
            } => {
                let m = lane_src_bits.len();
                let pname = format!("cdcprobe_c{j}_p0");
                let cname = format!("cdcprobe_c{j}_clk");
                probes.push(HarnessProbe {
                    name: pname.clone(),
                    bits: lane_src_bits.clone(),
                });
                probes.push(HarnessProbe {
                    name: cname.clone(),
                    bits: vec![dst_clk.bit_id],
                });
                let _ = writeln!(decls, "  reg {} c{j}_sp = {};", range(m), zeros(m));
                let _ = writeln!(decls, "  reg c{j}_dclk_q = 1'b0;");
                let _ = writeln!(
                    decls,
                    "  wire c{j}_rose = {};",
                    clk_edge_expr(
                        &format!("{cname}[0]"),
                        &format!("c{j}_dclk_q"),
                        dst_clk.edge
                    )
                );
                let _ = writeln!(seq, "    c{j}_sp <= {pname};");
                let _ = writeln!(seq, "    c{j}_dclk_q <= {cname}[0];");
                let _ = writeln!(
                    props,
                    "    if (armed && c{j}_rose) cdc_cov_{j}: cover ({pname} != c{j}_sp);"
                );
            }
            ObligationSpec::PayloadStability {
                payload_bits,
                cap_en_lits,
                dst_clk,
                ..
            } => {
                let en_bits: Vec<u32> = cap_en_lits.iter().map(|&(b, _)| b).collect();
                let pay_n = format!("cdcprobe_c{j}_pay");
                let en_n = format!("cdcprobe_c{j}_en");
                let clk_n = format!("cdcprobe_c{j}_clk");
                probes.push(HarnessProbe {
                    name: pay_n,
                    bits: payload_bits.clone(),
                });
                probes.push(HarnessProbe {
                    name: en_n.clone(),
                    bits: en_bits,
                });
                probes.push(HarnessProbe {
                    name: clk_n.clone(),
                    bits: vec![dst_clk.bit_id],
                });
                let en_terms: Vec<String> = cap_en_lits
                    .iter()
                    .enumerate()
                    .map(|(i, &(_, hi))| {
                        if hi {
                            format!("{en_n}[{i}]")
                        } else {
                            format!("~{en_n}[{i}]")
                        }
                    })
                    .collect();
                let en_active = if en_terms.is_empty() {
                    "1'b1".into()
                } else {
                    format!("({})", en_terms.join(" & "))
                };
                let _ = writeln!(decls, "  reg c{j}_dclk_q = 1'b0;");
                let _ = writeln!(
                    decls,
                    "  wire c{j}_rose = {};",
                    clk_edge_expr(
                        &format!("{clk_n}[0]"),
                        &format!("c{j}_dclk_q"),
                        dst_clk.edge
                    )
                );
                let _ = writeln!(decls, "  wire c{j}_cap = c{j}_rose && {en_active};");
                let _ = writeln!(seq, "    c{j}_dclk_q <= {clk_n}[0];");
                let _ = writeln!(props, "    if (armed) cdc_cov_{j}: cover (c{j}_cap);");
            }
            ObligationSpec::Fifo {
                wgray_bits,
                rgray_bits,
                johnson,
                ..
            } => {
                let p = wgray_bits.len();
                let wn = format!("cdcprobe_c{j}_w");
                let rn = format!("cdcprobe_c{j}_r");
                probes.push(HarnessProbe {
                    name: wn.clone(),
                    bits: wgray_bits.clone(),
                });
                probes.push(HarnessProbe {
                    name: rn.clone(),
                    bits: rgray_bits.clone(),
                });
                if *johnson {
                    let bw = (usize::BITS - (4 * p).leading_zeros()) as usize;
                    let pop_expr = |probe: &str| -> String {
                        let terms: Vec<String> = (0..p)
                            .map(|i| format!("{{{}'b0, {probe}[{i}]}}", bw - 1))
                            .collect();
                        format!("({})", terms.join(" + "))
                    };
                    let _ = writeln!(decls, "  wire {} c{j}_wpop = {};", range(bw), pop_expr(&wn));
                    let _ = writeln!(decls, "  wire {} c{j}_rpop = {};", range(bw), pop_expr(&rn));
                    let _ = writeln!(
                        decls,
                        "  wire {} c{j}_wbin = {wn}[{}] ? ({bw}'d{} - c{j}_wpop) : c{j}_wpop;",
                        range(bw),
                        p - 1,
                        2 * p
                    );
                    let _ = writeln!(
                        decls,
                        "  wire {} c{j}_rbin = {rn}[{}] ? ({bw}'d{} - c{j}_rpop) : c{j}_rpop;",
                        range(bw),
                        p - 1,
                        2 * p
                    );
                    let _ = writeln!(
                        decls,
                        "  wire {} c{j}_occ = (c{j}_wbin >= c{j}_rbin) ? (c{j}_wbin - c{j}_rbin) : (c{j}_wbin + {bw}'d{} - c{j}_rbin);",
                        range(bw),
                        2 * p
                    );
                    let _ = writeln!(
                        props,
                        "    if (armed) cdc_cov_{j}: cover (c{j}_occ != {});",
                        zeros(bw)
                    );
                } else {
                    let g2b = |probe: &str| -> String {
                        let terms: Vec<String> = (0..p)
                            .rev()
                            .map(|i| format!("(^{probe}[{}:{i}])", p - 1))
                            .collect();
                        format!("{{{}}}", terms.join(", "))
                    };
                    let _ = writeln!(
                        decls,
                        "  wire {} c{j}_occ = {} - {};",
                        range(p),
                        g2b(&wn),
                        g2b(&rn)
                    );
                    let _ = writeln!(
                        props,
                        "    if (armed) cdc_cov_{j}: cover (c{j}_occ != {});",
                        zeros(p)
                    );
                }
            }
            ObligationSpec::Pulse { .. } => unreachable!(),
        }
    }

    let (probed_json, _, active_bits) =
        build_probed_netlist_json_mode(base_json, nl, setup, &probes, CutMode::Full)?;
    let mut ports = build_harness_ports(nl, setup);
    for hp in &mut ports {
        if !hp.is_input {
            continue;
        }
        let Some(&pidx) = nl.port_by_name.get(&hp.name) else {
            continue;
        };
        let nl_port = &nl.ports[pidx];
        match &mut hp.role {
            PortRole::Data { bit_const, .. } => {
                for (b, &bid) in nl_port.bits.iter().enumerate() {
                    if bit_const.get(b).copied().flatten().is_none() && !active_bits.contains(&bid)
                    {
                        if let Some(slot) = bit_const.get_mut(b) {
                            *slot = Some(false);
                        }
                    }
                }
            }
            PortRole::Reset { bit_inactive, .. } => {
                for (b, &bid) in nl_port.bits.iter().enumerate() {
                    if !bid.is_const() && !active_bits.contains(&bid) {
                        if let Some(slot) = bit_inactive.get_mut(b) {
                            *slot = true;
                        }
                    }
                }
            }
            PortRole::Clock { .. } => {}
        }
    }
    prune_inactive_clocks(nl, &mut ports, &active_bits);
    let spec = HarnessSpec {
        top: nl.top_module.clone(),
        ports,
        probes,
        arm_rule: ArmRule::AllActive,
        min_reset_edges,
        common_reset,
    };
    Ok(Some((probed_json, harness_sv(&spec, &decls, &seq, &props))))
}

/// Compute an exact wire-by-wire, parameter-by-parameter, environment-aware canonical DAG
/// isomorphism transcript for `spec` under `mode`. Two obligations share a transcript iff
/// their probed transition systems (`dut_probed.json` + `harness.sv`) are isomorphic.
pub fn cone_isomorphism_key(
    nl: &Netlist,
    setup: &SetupResult,
    spec: &ObligationSpec,
    mode: CutMode,
) -> String {
    cone_isomorphism_key_until(nl, setup, spec, mode, None).unwrap_or_default()
}

pub fn cone_isomorphism_key_until(
    nl: &Netlist,
    setup: &SetupResult,
    spec: &ObligationSpec,
    mode: CutMode,
    deadline: Option<Instant>,
) -> Option<String> {
    if deadline.is_some_and(|dl| Instant::now() >= dl) {
        return None;
    }
    let mut out = String::with_capacity(1024);
    let mut groups: Vec<Vec<u32>> = Vec::new();
    let mut cone_roots: Vec<u32> = Vec::new();

    match spec {
        ObligationSpec::Gray { bus_bits } => {
            let _ = write!(out, "GRAY({mode:?});");
            groups.push(bus_bits.clone());
            cone_roots.extend(bus_bits.iter().copied());
        }
        ObligationSpec::Reconvergence {
            lane_src_bits,
            dst_clk,
        } => {
            let _ = write!(out, "RECONV({mode:?},{:?});", dst_clk.edge);
            groups.push(lane_src_bits.clone());
            groups.push(vec![dst_clk.bit_id]);
            cone_roots.extend(lane_src_bits.iter().copied());
            cone_roots.push(dst_clk.bit_id);
        }
        ObligationSpec::Fifo {
            wgray_bits,
            rgray_bits,
            max_occupancy,
            johnson,
        } => {
            let _ = write!(out, "FIFO({mode:?},cap={max_occupancy:?},j={johnson});");
            groups.push(wgray_bits.clone());
            groups.push(rgray_bits.clone());
            cone_roots.extend(wgray_bits.iter().copied());
            cone_roots.extend(rgray_bits.iter().copied());
        }
        ObligationSpec::PayloadStability {
            payload_bits,
            cap_en_lits,
            dst_clk,
            clock_ratio,
        } => {
            let pols: String = cap_en_lits
                .iter()
                .map(|(_, hi)| if *hi { '+' } else { '-' })
                .collect();
            let ratio_tag = clock_ratio
                .map(|(sc, n, d)| format!("{:?}:{:?}/{:?}", sc.edge, n, d))
                .unwrap_or_default();
            let _ = write!(out, "STAB({mode:?},{pols},{:?},{ratio_tag});", dst_clk.edge);
            let en_bits: Vec<u32> = cap_en_lits.iter().map(|(b, _)| *b).collect();
            let mut clk_bits = vec![dst_clk.bit_id];
            if let Some((sc, _, _)) = clock_ratio {
                clk_bits.push(sc.bit_id);
            }
            groups.push(payload_bits.clone());
            groups.push(en_bits.clone());
            groups.push(clk_bits.clone());
            cone_roots.extend(payload_bits.iter().copied());
            cone_roots.extend(en_bits);
            cone_roots.extend(clk_bits);
        }
        ObligationSpec::Pulse {
            src_input_port,
            src_input_bit,
            dst_bit,
            src_clk,
            dst_clk,
            max_src_per_dst,
            max_dst_per_src,
            max_dst_latency,
        } => {
            let _ = write!(
                out,
                "PULSE({mode:?},{:?},{:?},{max_src_per_dst:?},{max_dst_per_src:?},{max_dst_latency});",
                src_clk.edge, dst_clk.edge
            );
            let pulse_bid = nl
                .port_by_name
                .get(src_input_port)
                .and_then(|&pi| nl.ports[pi].bits.get(*src_input_bit))
                .map(|b| b.0)
                .unwrap_or(0);
            groups.push(vec![pulse_bid]);
            let pbits = vec![*dst_bit, src_clk.bit_id, dst_clk.bit_id];
            groups.push(pbits.clone());
            cone_roots.extend(pbits);
        }
    }

    let cone = compute_cut_cone(nl, setup, &cone_roots, mode, deadline)?;

    let arm_rule = spec_arm_rule(nl, setup, spec);
    // Map primary input BitId -> `(role_tag, Option<(clk_port, clk_bit)>)`.
    let hports = build_harness_ports(nl, setup);
    let mut in_role_map: HashMap<BitId, (String, Option<(String, usize)>)> = HashMap::new();
    for hp in &hports {
        if !hp.is_input {
            continue;
        }
        let Some(&pidx) = nl.port_by_name.get(&hp.name) else {
            continue;
        };
        for (bpos, &bid) in nl.ports[pidx].bits.iter().enumerate() {
            if bid.is_const() {
                continue;
            }
            let entry = match &hp.role {
                PortRole::Clock {
                    bit_const,
                    bit_edge,
                    ..
                } => match bit_const.get(bpos).copied().flatten() {
                    Some(true) => ("CLK:C1".to_string(), None),
                    Some(false) => ("CLK:C0".to_string(), None),
                    None => {
                        let ech = match bit_edge.get(bpos).copied().unwrap_or(ClockEdge::Posedge) {
                            ClockEdge::Posedge => 'P',
                            ClockEdge::Negedge => 'N',
                        };
                        (format!("CLK:{ech}"), Some((hp.name.clone(), bpos)))
                    }
                },
                PortRole::Reset {
                    bit_active_low,
                    bit_clocks,
                    bit_domains,
                    bit_const,
                    ..
                } => {
                    if let Some(c) = bit_const.get(bpos).copied().flatten() {
                        (format!("RST:C{}", c as u8), None)
                    } else {
                        let dom_opt = bit_domains.get(bpos).copied().flatten();
                        let arm_tag = match (dom_opt, &arm_rule) {
                            (None, _) | (_, ArmRule::AllActive) => "ARM",
                            (Some(d), ArmRule::Domains(set)) if set.contains(&d) => "ARM",
                            (Some(_), ArmRule::Domains(_)) => "FREE",
                            (Some(d), ArmRule::FifoEither { wdoms, .. }) if wdoms.contains(&d) => {
                                "FIFOW"
                            }
                            (Some(d), ArmRule::FifoEither { rdoms, .. }) if rdoms.contains(&d) => {
                                "FIFOR"
                            }
                            (Some(_), ArmRule::FifoEither { .. }) => "FREE",
                        };
                        let (cref, ech) = match bit_clocks.get(bpos).cloned().flatten() {
                            Some((cp, cb, ClockEdge::Negedge)) => (Some((cp, cb)), 'N'),
                            Some((cp, cb, ClockEdge::Posedge)) => (Some((cp, cb)), 'P'),
                            None => (None, '-'),
                        };
                        let al = bit_active_low.get(bpos).copied().unwrap_or(true);
                        (format!("RST:{}:{arm_tag}:{ech}", al as u8), cref)
                    }
                }
                PortRole::Data {
                    bit_clocks,
                    bit_const,
                    bit_quasi_static,
                } => {
                    let ctag = match bit_const.get(bpos).copied().flatten() {
                        Some(true) => "K1",
                        Some(false) => "K0",
                        None if bit_quasi_static.get(bpos).copied().unwrap_or(false) => "QSTATIC",
                        None => "FREE",
                    };
                    let (cref, ech) = match bit_clocks.get(bpos).cloned().flatten() {
                        Some((cp, cb, ClockEdge::Negedge)) => (Some((cp, cb)), 'N'),
                        Some((cp, cb, ClockEdge::Posedge)) => (Some((cp, cb)), 'P'),
                        None => (None, '-'),
                    };
                    (format!("DATA:{ctag}:{ech}"), cref)
                }
            };
            in_role_map.insert(bid, entry);
        }
    }

    let memid_peers = build_memid_peers(nl);
    let mut bit_canon: HashMap<BitId, usize> = HashMap::new();
    let mut step_canon: HashMap<BitId, usize> = HashMap::new();
    let mut cell_canon: HashMap<CellId, usize> = HashMap::new();
    let mut clk_canon: HashMap<(String, usize), usize> = HashMap::new();
    let mut mem_canon: HashMap<String, usize> = HashMap::new();
    let mut work: VecDeque<BitId> = VecDeque::new();

    let ref_bit = |b: BitId,
                   allow_step_subst: bool,
                   bit_canon: &mut HashMap<BitId, usize>,
                   step_canon: &mut HashMap<BitId, usize>,
                   work: &mut VecDeque<BitId>|
     -> String {
        if b == BitId::CONST_0 {
            return "0".into();
        }
        if b == BitId::CONST_1 {
            return "1".into();
        }
        if b == BitId::CONST_X {
            return "x".into();
        }
        if b == BitId::CONST_Z {
            return "z".into();
        }
        if allow_step_subst && cone.step_cut_bits.contains(&b) {
            let next = step_canon.len();
            let sid = *step_canon.entry(b).or_insert(next);
            return format!("S{sid}");
        }
        let next = bit_canon.len();
        let id = *bit_canon.entry(b).or_insert_with(|| {
            work.push_back(b);
            next
        });
        format!("B{id}")
    };

    for (gi, grp) in groups.iter().enumerate() {
        let _ = write!(out, "G{gi}[");
        for &raw in grp {
            let tok = ref_bit(
                BitId(raw),
                false,
                &mut bit_canon,
                &mut step_canon,
                &mut work,
            );
            let _ = write!(out, "{tok},");
        }
        out.push_str("];");
    }

    let mut canon_steps = 0usize;
    while let Some(b) = work.pop_front() {
        canon_steps += 1;
        if (canon_steps & 127) == 0 && deadline.is_some_and(|dl| Instant::now() >= dl) {
            return None;
        }
        let bid = bit_canon[&b];
        if let Some(&ca) = setup.domain_map.case_analysis.get(&b) {
            let _ = write!(out, "CA(B{bid}={});", ca as u8);
        }
        if let Some(iv) = nl.bit_init.get(&b) {
            let _ = write!(out, "INIT(B{bid}={iv});");
        }
        match nl.driver_of(b) {
            None => {
                let _ = write!(out, "B{bid}=U;");
            }
            Some(BitDriver::Port { .. }) => {
                if let Some((rtag, cref)) = in_role_map.get(&b) {
                    let cslot = match cref {
                        Some(ck) => {
                            let next = clk_canon.len();
                            let cid = *clk_canon.entry(ck.clone()).or_insert(next);
                            format!("D{cid}")
                        }
                        None => "D-".into(),
                    };
                    let _ = write!(out, "B{bid}=P({rtag},{cslot});");
                } else {
                    let _ = write!(out, "B{bid}=P?;");
                }
            }
            Some(BitDriver::CellOut {
                cell_id,
                pin_idx,
                bit_pos,
            }) => {
                let is_new = !cell_canon.contains_key(&cell_id);
                let next_c = cell_canon.len();
                let cid = *cell_canon.entry(cell_id).or_insert(next_c);
                let cell = nl.cell(cell_id);
                let opin = cell
                    .outputs
                    .get(pin_idx as usize)
                    .map(|(n, _)| n.as_str())
                    .unwrap_or("Y");
                let _ = write!(out, "B{bid}=C{cid}.{opin}[{bit_pos}];");

                if is_new {
                    let is_cut = cone.cut_flops.contains(&cell_id);
                    let mut newly_seen_memid: Option<String> = None;
                    let _ = write!(
                        out,
                        "C{cid}:{}{}(",
                        if is_cut { "CUT:" } else { "" },
                        cell.type_name
                    );
                    let mut params: Vec<(&str, &str)> = cell
                        .parameters
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    params.sort_unstable_by_key(|&(k, _)| k);
                    for (pk, pv) in params {
                        if pk == "MEMID" {
                            let first_time = !mem_canon.contains_key(pv);
                            if first_time {
                                newly_seen_memid = Some(pv.to_string());
                            }
                            let next_m = mem_canon.len();
                            let mid = *mem_canon.entry(pv.to_string()).or_insert(next_m);
                            let _ = write!(out, "MEMID=M{mid},");
                            if first_time {
                                if let Some(md) = nl.memory_decl(pv) {
                                    let _ = write!(
                                        out,
                                        "MDECL(W={},S={},O={}),",
                                        md.width, md.size, md.start_offset
                                    );
                                } else {
                                    out.push_str("MDECL(-),");
                                }
                            }
                        } else {
                            let _ = write!(out, "{pk}={pv},");
                        }
                    }
                    for (oname, obits) in &cell.outputs {
                        for (opos, &ob) in obits.iter().enumerate() {
                            if let Some(iv) = nl.bit_init.get(&ob) {
                                let _ = write!(out, "OINIT({oname}[{opos}]={iv}),");
                            }
                        }
                    }
                    out.push('|');
                    if is_cut {
                        for (pname, pbits) in &cell.inputs {
                            if matches!(pname.as_str(), "CLK" | "ARST" | "ALOAD" | "AD") {
                                let _ = write!(out, "{pname}:[");
                                for &ib in pbits {
                                    // Retained pins on cut flops are NOT rewritten by `step_subst` in JSON.
                                    let tok = ref_bit(
                                        ib,
                                        false,
                                        &mut bit_canon,
                                        &mut step_canon,
                                        &mut work,
                                    );
                                    let _ = write!(out, "{tok},");
                                }
                                out.push_str("],");
                            }
                        }
                    } else {
                        for (pname, pbits) in &cell.inputs {
                            let _ = write!(out, "{pname}:[");
                            for &ib in pbits {
                                let tok =
                                    ref_bit(ib, true, &mut bit_canon, &mut step_canon, &mut work);
                                let _ = write!(out, "{tok},");
                            }
                            out.push_str("],");
                        }
                    }
                    out.push_str(");");

                    if let Some(ref mkey) = newly_seen_memid {
                        let mid = mem_canon[mkey];
                        if let Some(peers) = memid_peers.get(mkey.as_str()) {
                            for &peer_id in peers {
                                if peer_id == cell_id
                                    || !cone.cell_hop.contains_key(&peer_id)
                                    || cell_canon.contains_key(&peer_id)
                                {
                                    continue;
                                }
                                let next_pc = cell_canon.len();
                                let pcid = *cell_canon.entry(peer_id).or_insert(next_pc);
                                let pcell = nl.cell(peer_id);
                                let _ = write!(out, "MPEER(C{pcid}:{}(", pcell.type_name);
                                let mut pparams: Vec<(&str, &str)> = pcell
                                    .parameters
                                    .iter()
                                    .map(|(k, v)| (k.as_str(), v.as_str()))
                                    .collect();
                                pparams.sort_unstable_by_key(|&(k, _)| k);
                                for (pk, pv) in pparams {
                                    if pk == "MEMID" {
                                        let _ = write!(out, "MEMID=M{mid},");
                                    } else {
                                        let _ = write!(out, "{pk}={pv},");
                                    }
                                }
                                for (oname, obits) in &pcell.outputs {
                                    for (opos, &ob) in obits.iter().enumerate() {
                                        if let Some(iv) = nl.bit_init.get(&ob) {
                                            let _ = write!(out, "OINIT({oname}[{opos}]={iv}),");
                                        }
                                    }
                                }
                                out.push('|');
                                for (pname, pbits) in &pcell.inputs {
                                    let _ = write!(out, "{pname}:[");
                                    for &ib in pbits {
                                        let tok = ref_bit(
                                            ib,
                                            true,
                                            &mut bit_canon,
                                            &mut step_canon,
                                            &mut work,
                                        );
                                        let _ = write!(out, "{tok},");
                                    }
                                    out.push_str("],");
                                }
                                out.push_str("));");
                            }
                        }
                    }
                }
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str, is_input: bool, width: usize, role: PortRole) -> HarnessPort {
        HarnessPort {
            name: name.into(),
            is_input,
            width,
            role,
        }
    }

    #[test]
    fn emits_environment_probes_and_fallbacks() {
        let spec = HarnessSpec {
            top: "dut_top".into(),
            ports: vec![
                port(
                    "clk_a",
                    true,
                    1,
                    PortRole::Clock {
                        bit_inactive: vec![false],
                        bit_const: vec![None],
                        bit_edge: vec![ClockEdge::Posedge],
                    },
                ),
                port(
                    "rst_n",
                    true,
                    1,
                    PortRole::Reset {
                        bit_active_low: vec![true],
                        bit_clocks: vec![None],
                        bit_domains: vec![None],
                        bit_inactive: vec![false],
                        bit_const: vec![None],
                    },
                ),
                port(
                    "d_in",
                    true,
                    1,
                    PortRole::Data {
                        bit_clocks: vec![Some(("clk_a".into(), 0, ClockEdge::Posedge))],
                        bit_const: vec![None],
                        bit_quasi_static: vec![false],
                    },
                ),
                port(
                    "s_in",
                    true,
                    4,
                    PortRole::Data {
                        bit_clocks: vec![None; 4],
                        bit_const: vec![None; 4],
                        bit_quasi_static: vec![false; 4],
                    },
                ),
                port(
                    "q",
                    false,
                    2,
                    PortRole::Data {
                        bit_clocks: vec![],
                        bit_const: vec![],
                        bit_quasi_static: vec![],
                    },
                ),
            ],
            probes: vec![HarnessProbe {
                name: "cdcprobe_0".into(),
                bits: vec![4, 5],
            }],
            arm_rule: ArmRule::AllActive,
            min_reset_edges: LOCAL_RESET_EDGES,
            common_reset: false,
        };
        let sv = harness_sv(&spec, "", "", "    if (armed) assert (1'b1);\n");
        assert!(sv.contains("module cdc_formal_harness;"), "{sv}");
        assert!(
            sv.contains("assume (__port_2_d_in == __port_2_d_in_q)"),
            "{sv}"
        );
        assert!(sv.contains("!__rose_0[0]"), "{sv}");
        assert!(
            sv.contains("if (step != 0 && !rose_any) assume (__port_3_s_in == __port_3_s_in_q);"),
            "{sv}"
        );
        assert!(sv.contains("__ra_1 = ~__port_1_rst_n;"), "{sv}");
        assert!(sv.contains(".\\d_in (__port_2_d_in)"), "{sv}");
        assert!(sv.contains(".\\cdcprobe_0 (cdcprobe_0)"), "{sv}");
        assert!(sv.contains("wire armed"), "{sv}");
        assert!(sv.trim_end().ends_with("endmodule"));
    }

    #[test]
    fn short_wire_init_does_not_collide_with_zero_padded_init() {
        use crate::model::RunProfile;
        use crate::setup::census::{run_setup, SetupOptions};
        use crate::setup::sdc::SdcConstraints;

        let raw = r#"{
  "modules": {
    "top": {
      "attributes": { "top": "00000000000000000000000000000001" },
      "ports": {
        "clk": { "direction": "input", "bits": [2] },
        "din": { "direction": "input", "bits": [3, 4] }
      },
      "cells": {
        "ff_short": {
          "type": "$dff",
          "parameters": { "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000010" },
          "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "D": [3, 4], "Q": [5, 6] }
        },
        "ff_padded": {
          "type": "$dff",
          "parameters": { "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000010" },
          "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "D": [3, 4], "Q": [7, 8] }
        }
      },
      "netnames": {
        "q_short": { "hide_name": 0, "bits": [5, 6], "attributes": { "init": "1" } },
        "q_padded": { "hide_name": 0, "bits": [7, 8], "attributes": { "init": "01" } }
      }
    }
  }
}"#;
        let nl = Netlist::from_yosys_json_str(raw, "test_init", Some("top")).unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk -period 10 [get_ports clk]\nset_input_delay 1 -clock clk [get_ports din]\n",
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

        let q_short_bits: Vec<u32> = nl.cells[0].outputs[0].1.iter().map(|b| b.0).collect();
        let q_pad_bits: Vec<u32> = nl.cells[1].outputs[0].1.iter().map(|b| b.0).collect();
        assert_eq!(
            nl.bit_init.get(&BitId(q_short_bits[0])).map(String::as_str),
            Some("1")
        );
        assert_eq!(nl.bit_init.get(&BitId(q_short_bits[1])), None);
        assert_eq!(
            nl.bit_init.get(&BitId(q_pad_bits[0])).map(String::as_str),
            Some("1")
        );
        assert_eq!(
            nl.bit_init.get(&BitId(q_pad_bits[1])).map(String::as_str),
            Some("0")
        );

        let k_short = cone_isomorphism_key(
            &nl,
            &setup,
            &ObligationSpec::Gray {
                bus_bits: q_short_bits,
            },
            CutMode::Full,
        );
        let k_pad = cone_isomorphism_key(
            &nl,
            &setup,
            &ObligationSpec::Gray {
                bus_bits: q_pad_bits,
            },
            CutMode::Full,
        );
        assert_ne!(
            k_short, k_pad,
            "short 1-bit init must not collide with zero-padded 2-bit init"
        );
    }

    fn split_memory_fixture() -> (Netlist, Value, SetupResult, Vec<u32>, Vec<u32>) {
        use crate::model::RunProfile;
        use crate::setup::census::{run_setup, SetupOptions};
        use crate::setup::sdc::SdcConstraints;

        let raw = r#"{
  "modules": {
    "top": {
      "attributes": { "top": "00000000000000000000000000000001" },
      "ports": {
        "clk": { "direction": "input", "bits": [2] },
        "din": { "direction": "input", "bits": [3, 4] }
      },
      "cells": {
        "m0_rd": {
          "type": "$memrd_v2",
          "parameters": { "MEMID": "\\mem0", "ABITS": "1", "WIDTH": "2", "CLK_ENABLE": "0", "CLK_POLARITY": "1" },
          "port_directions": { "CLK": "input", "EN": "input", "ARST": "input", "SRST": "input", "ADDR": "input", "DATA": "output" },
          "connections": { "CLK": ["0"], "EN": ["1"], "ARST": ["0"], "SRST": ["0"], "ADDR": [3], "DATA": [9, 10] }
        },
        "m0_wr": {
          "type": "$memwr_v2",
          "parameters": { "MEMID": "\\mem0", "ABITS": "1", "WIDTH": "2", "CLK_ENABLE": "1", "CLK_POLARITY": "1", "PORTID": "0", "PRIORITY_MASK": "" },
          "port_directions": { "CLK": "input", "EN": "input", "ADDR": "input", "DATA": "input" },
          "connections": { "CLK": [2], "EN": ["1", "1"], "ADDR": [3], "DATA": [3, 4] }
        },
        "m0_init": {
          "type": "$meminit_v2",
          "parameters": { "MEMID": "\\mem0", "ABITS": "1", "WIDTH": "2", "WORDS": "1", "PRIORITY": "0" },
          "port_directions": { "ADDR": "input", "DATA": "input", "EN": "input" },
          "connections": { "ADDR": ["0"], "DATA": ["0", "0"], "EN": ["1", "1"] }
        },
        "m1_rd": {
          "type": "$memrd_v2",
          "parameters": { "MEMID": "\\mem1", "ABITS": "1", "WIDTH": "2", "CLK_ENABLE": "0", "CLK_POLARITY": "1" },
          "port_directions": { "CLK": "input", "EN": "input", "ARST": "input", "SRST": "input", "ADDR": "input", "DATA": "output" },
          "connections": { "CLK": ["0"], "EN": ["1"], "ARST": ["0"], "SRST": ["0"], "ADDR": [3], "DATA": [11, 12] }
        },
        "m1_wr": {
          "type": "$memwr_v2",
          "parameters": { "MEMID": "\\mem1", "ABITS": "1", "WIDTH": "2", "CLK_ENABLE": "1", "CLK_POLARITY": "1", "PORTID": "0", "PRIORITY_MASK": "" },
          "port_directions": { "CLK": "input", "EN": "input", "ADDR": "input", "DATA": "input" },
          "connections": { "CLK": [2], "EN": ["1", "1"], "ADDR": [3], "DATA": [3, 4] }
        },
        "m1_init": {
          "type": "$meminit_v2",
          "parameters": { "MEMID": "\\mem1", "ABITS": "1", "WIDTH": "2", "WORDS": "1", "PRIORITY": "0" },
          "port_directions": { "ADDR": "input", "DATA": "input", "EN": "input" },
          "connections": { "ADDR": ["0"], "DATA": ["0", "0"], "EN": ["1", "1"] }
        }
      },
      "memories": {
        "mem0": { "hide_name": 0, "attributes": {}, "width": 2, "size": 4, "start_offset": 0 },
        "mem1": { "hide_name": 0, "attributes": {}, "width": 2, "size": 8, "start_offset": 2 }
      },
      "netnames": {}
    }
  }
}"#;
        let nl = Netlist::from_yosys_json_str(raw, "test_split_mem", Some("top")).unwrap();
        let base_json: Value = serde_json::from_str(raw).unwrap();
        let sdc = SdcConstraints::parse(
            "create_clock -name clk -period 10 [get_ports clk]\nset_input_delay 1 -clock clk [get_ports din]\n",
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
        let m0_bits: Vec<u32> = nl.cells[0].outputs[0].1.iter().map(|b| b.0).collect();
        let m1_bits: Vec<u32> = nl.cells[3].outputs[0].1.iter().map(|b| b.0).collect();
        (nl, base_json, setup, m0_bits, m1_bits)
    }

    #[test]
    fn split_memory_pruning_drops_unused_peer_memory_cells() {
        let (nl, base_json, setup, m0_bits, _) = split_memory_fixture();
        let (probed_m0, _, _) = build_probed_netlist_json_mode(
            &base_json,
            &nl,
            &setup,
            &[HarnessProbe {
                name: "p0".into(),
                bits: m0_bits,
            }],
            CutMode::Full,
        )
        .unwrap();
        let kept_m0 = probed_m0["modules"]["top"]["cells"].as_object().unwrap();
        assert!(kept_m0.contains_key("m0_rd"));
        assert!(kept_m0.contains_key("m0_wr"));
        assert!(kept_m0.contains_key("m0_init"));
        assert!(!kept_m0.contains_key("m1_rd"));
        let kept_mems = probed_m0["modules"]["top"]["memories"].as_object().unwrap();
        assert!(kept_mems.contains_key("mem0"));
        assert!(!kept_mems.contains_key("mem1"));
    }

    #[test]
    fn split_memory_cone_key_distinguishes_memory_geometry() {
        let (nl, _, setup, m0_bits, m1_bits) = split_memory_fixture();
        let k_m0 = cone_isomorphism_key(
            &nl,
            &setup,
            &ObligationSpec::Gray { bus_bits: m0_bits },
            CutMode::Full,
        );
        let k_m1 = cone_isomorphism_key(
            &nl,
            &setup,
            &ObligationSpec::Gray { bus_bits: m1_bits },
            CutMode::Full,
        );
        assert_ne!(
            k_m0, k_m1,
            "identical split memory ports differing only in `memories` declaration (size/start_offset) must not collide"
        );
    }

    fn cut_flop_arst_fixture() -> (Netlist, Value, SetupResult, Vec<u32>, Vec<u32>) {
        use crate::model::RunProfile;
        use crate::setup::census::{run_setup, SetupOptions};
        use crate::setup::sdc::SdcConstraints;

        let cut_raw = r#"{
  "modules": {
    "top": {
      "attributes": { "top": "00000000000000000000000000000001" },
      "ports": {
        "clk": { "direction": "input", "bits": [2] },
        "step_a": { "direction": "input", "bits": [3] },
        "step_b": { "direction": "input", "bits": [4] }
      },
      "cells": {
        "step_gate": {
          "type": "$and",
          "parameters": { "A_SIGNED": "0", "B_SIGNED": "0", "A_WIDTH": "1", "B_WIDTH": "1", "Y_WIDTH": "1" },
          "port_directions": { "A": "input", "B": "input", "Y": "output" },
          "connections": { "A": [3], "B": [4], "Y": [9] }
        },
        "cnt0": {
          "type": "$dff",
          "parameters": { "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000010" },
          "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "D": [15, 11], "Q": [12, 13] }
        },
        "add0": {
          "type": "$add",
          "parameters": { "A_SIGNED": "0", "B_SIGNED": "0", "A_WIDTH": "2", "B_WIDTH": "2", "Y_WIDTH": "2" },
          "port_directions": { "A": "input", "B": "input", "Y": "output" },
          "connections": { "A": [12, 13], "B": [9, "0"], "Y": [10, 11] }
        },
        "up0": {
          "type": "$adff",
          "parameters": { "CLK_POLARITY": "1", "ARST_POLARITY": "1", "ARST_VALUE": "0", "WIDTH": "1" },
          "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "ARST": [9], "D": [4], "Q": [14] }
        },
        "xor0": {
          "type": "$xor",
          "parameters": { "A_SIGNED": "0", "B_SIGNED": "0", "A_WIDTH": "1", "B_WIDTH": "1", "Y_WIDTH": "1" },
          "port_directions": { "A": "input", "B": "input", "Y": "output" },
          "connections": { "A": [10], "B": [14], "Y": [15] }
        },
        "cnt1": {
          "type": "$dff",
          "parameters": { "CLK_POLARITY": "1", "WIDTH": "00000000000000000000000000000010" },
          "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "D": [25, 21], "Q": [22, 23] }
        },
        "add1": {
          "type": "$add",
          "parameters": { "A_SIGNED": "0", "B_SIGNED": "0", "A_WIDTH": "2", "B_WIDTH": "2", "Y_WIDTH": "2" },
          "port_directions": { "A": "input", "B": "input", "Y": "output" },
          "connections": { "A": [22, 23], "B": [9, "0"], "Y": [20, 21] }
        },
        "up1": {
          "type": "$adff",
          "parameters": { "CLK_POLARITY": "1", "ARST_POLARITY": "1", "ARST_VALUE": "0", "WIDTH": "1" },
          "port_directions": { "CLK": "input", "ARST": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "ARST": [4], "D": [4], "Q": [24] }
        },
        "xor1": {
          "type": "$xor",
          "parameters": { "A_SIGNED": "0", "B_SIGNED": "0", "A_WIDTH": "1", "B_WIDTH": "1", "Y_WIDTH": "1" },
          "port_directions": { "A": "input", "B": "input", "Y": "output" },
          "connections": { "A": [20], "B": [24], "Y": [25] }
        }
      },
      "netnames": {}
    }
  }
}"#;
        let cnl = Netlist::from_yosys_json_str(cut_raw, "test_cut_arst", Some("top")).unwrap();
        let cbase: Value = serde_json::from_str(cut_raw).unwrap();
        let csdc = SdcConstraints::parse(
            "create_clock -name clk -period 10 [get_ports clk]\nset_input_delay 1 -clock clk [get_ports {step_a step_b}]\n",
        )
        .unwrap();
        let csetup = run_setup(
            &cnl,
            None,
            Some(&csdc),
            SetupOptions {
                profile: RunProfile::Engineer,
                clock_trace_depth: 8,
            },
        );
        let g0: Vec<u32> = cnl.cells[1].outputs[0].1.iter().map(|b| b.0).collect();
        let g1: Vec<u32> = cnl.cells[5].outputs[0].1.iter().map(|b| b.0).collect();
        (cnl, cbase, csetup, g0, g1)
    }

    #[test]
    fn cut_flop_arst_retains_original_driver_without_step_substitution() {
        let (cnl, cbase, csetup, g0, _) = cut_flop_arst_fixture();
        let (pjson0, _, _) = build_probed_netlist_json_mode(
            &cbase,
            &cnl,
            &csetup,
            &[HarnessProbe {
                name: "p0".into(),
                bits: g0,
            }],
            CutMode::GrayCounter,
        )
        .unwrap();
        assert_eq!(
            pjson0["modules"]["top"]["cells"]["up0"]["connections"]["ARST"][0],
            json!(9),
            "cut flop ARST must retain original bit 9 even when bit 9 is in step_cut_bits"
        );
        assert!(
            pjson0["modules"]["top"]["cells"]
                .as_object()
                .unwrap()
                .contains_key("step_gate"),
            "driver of cut flop ARST must be retained in probed JSON"
        );
    }

    #[test]
    fn cut_flop_arst_cone_key_hashes_reset_driver_without_step_substitution() {
        let (cnl, _, csetup, g0, g1) = cut_flop_arst_fixture();
        let ck0 = cone_isomorphism_key(
            &cnl,
            &csetup,
            &ObligationSpec::Gray { bus_bits: g0 },
            CutMode::GrayCounter,
        );
        let ck1 = cone_isomorphism_key(
            &cnl,
            &csetup,
            &ObligationSpec::Gray { bus_bits: g1 },
            CutMode::GrayCounter,
        );
        assert!(
            !ck0.contains("ARST:[S0"),
            "cut flop ARST must not substitute S0: {ck0}"
        );
        assert!(
            ck0.contains("$and"),
            "cut flop ARST driver must be hashed into key: {ck0}"
        );
        assert_ne!(
            ck0, ck1,
            "cut flop ARST=step_gate vs ARST=step_b must not collide"
        );
    }

    #[test]
    fn aldff_cut_eligibility_requires_constant_async_load_data() {
        let aldff_raw = r#"{
  "modules": {
    "top": {
      "attributes": { "top": "00000000000000000000000000000001" },
      "ports": {
        "clk": { "direction": "input", "bits": [2] },
        "rst": { "direction": "input", "bits": [3] },
        "ad_dyn": { "direction": "input", "bits": [4] }
      },
      "cells": {
        "al_const0": {
          "type": "$aldff",
          "parameters": { "CLK_POLARITY": "1", "ALOAD_POLARITY": "1", "WIDTH": "1" },
          "port_directions": { "CLK": "input", "ALOAD": "input", "AD": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "ALOAD": [3], "AD": ["0"], "D": [4], "Q": [10] }
        },
        "al_const1": {
          "type": "$aldff",
          "parameters": { "CLK_POLARITY": "1", "ALOAD_POLARITY": "1", "WIDTH": "1" },
          "port_directions": { "CLK": "input", "ALOAD": "input", "AD": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "ALOAD": [3], "AD": ["1"], "D": [4], "Q": [11] }
        },
        "al_dyn": {
          "type": "$aldff",
          "parameters": { "CLK_POLARITY": "1", "ALOAD_POLARITY": "1", "WIDTH": "1" },
          "port_directions": { "CLK": "input", "ALOAD": "input", "AD": "input", "D": "input", "Q": "output" },
          "connections": { "CLK": [2], "ALOAD": [3], "AD": [4], "D": [4], "Q": [12] }
        }
      },
      "netnames": {}
    }
  }
}"#;
        let anl = Netlist::from_yosys_json_str(aldff_raw, "test_aldff", Some("top")).unwrap();
        assert!(can_soundly_cut_flop(&anl.cells[0]));
        assert!(can_soundly_cut_flop(&anl.cells[1]));
        assert!(!can_soundly_cut_flop(&anl.cells[2]));
    }

    #[test]
    fn probed_netlist_rejects_probe_name_collision_with_dut_port_or_netname() {
        use crate::model::RunProfile;
        use crate::setup::census::{run_setup, SetupOptions};
        use crate::setup::sdc::SdcConstraints;

        for (label, raw) in [
            (
                "port_collision",
                r#"{
                  "modules": {
                    "top": {
                      "attributes": { "top": "1" },
                      "ports": {
                        "clk": { "direction": "input", "bits": [2] },
                        "cdcprobe_0": { "direction": "input", "bits": [3] }
                      },
                      "cells": {},
                      "netnames": {}
                    }
                  }
                }"#,
            ),
            (
                "netname_collision",
                r#"{
                  "modules": {
                    "top": {
                      "attributes": { "top": "1" },
                      "ports": {
                        "clk": { "direction": "input", "bits": [2] },
                        "din": { "direction": "input", "bits": [3] }
                      },
                      "cells": {},
                      "netnames": {
                        "cdcprobe_0": { "hide_name": 0, "bits": [3], "attributes": {} }
                      }
                    }
                  }
                }"#,
            ),
        ] {
            let nl = Netlist::from_yosys_json_str(raw, label, Some("top")).unwrap();
            let base: Value = serde_json::from_str(raw).unwrap();
            let sdc = SdcConstraints::parse("create_clock -name clk -period 10 [get_ports clk]\n")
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
            let err = build_probed_netlist_json_mode(
                &base,
                &nl,
                &setup,
                &[HarnessProbe {
                    name: "cdcprobe_0".into(),
                    bits: vec![3],
                }],
                CutMode::Full,
            )
            .expect_err("expected probe collision error");
            assert!(
                err.contains("formal probe name collision") && err.contains("cdcprobe_0"),
                "{label}: {err}"
            );
        }
    }

    #[test]
    fn sv_ident_escapes_dotted_and_keyword_dut_names_for_harness() {
        let spec = HarnessSpec {
            top: "my.top".into(),
            ports: vec![
                port(
                    "clk",
                    true,
                    1,
                    PortRole::Clock {
                        bit_inactive: vec![false],
                        bit_const: vec![None],
                        bit_edge: vec![ClockEdge::Posedge],
                    },
                ),
                port(
                    "data.in",
                    true,
                    1,
                    PortRole::Data {
                        bit_clocks: vec![Some(("clk".into(), 0, ClockEdge::Posedge))],
                        bit_const: vec![None],
                        bit_quasi_static: vec![false],
                    },
                ),
                port(
                    "do",
                    false,
                    1,
                    PortRole::Data {
                        bit_clocks: vec![],
                        bit_const: vec![],
                        bit_quasi_static: vec![],
                    },
                ),
                port(
                    "\\alias ",
                    false,
                    1,
                    PortRole::Data {
                        bit_clocks: vec![],
                        bit_const: vec![],
                        bit_quasi_static: vec![],
                    },
                ),
            ],
            probes: vec![],
            arm_rule: ArmRule::AllActive,
            min_reset_edges: LOCAL_RESET_EDGES,
            common_reset: false,
        };
        let sv = harness_sv(&spec, "", "", "");
        assert!(sv.contains("  \\my.top  dut ("), "{sv}");
        assert!(sv.contains(".\\data.in (__port_1_data_in)"), "{sv}");
        assert!(sv.contains(".\\do (__port_2_do)"), "{sv}");
        assert!(sv.contains(".\\alias (__port_3__alias_)"), "{sv}");
    }
}
