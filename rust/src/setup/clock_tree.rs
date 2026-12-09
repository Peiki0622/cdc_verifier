//! Backward clock-tree tracer: resolves every FF / Latch / Memory clock pin to declared domains.

use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist};
use crate::model::ClockEdge;
use crate::setup::domain_map::{DomainId, DomainMap};
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockAssignStatus {
    Assigned {
        domains: Vec<DomainId>,
        effective_edge: ClockEdge,
        hops: usize,
        via_mux: bool,
        via_icg: bool,
        via_divider: bool,
    },
    Unassigned {
        reason: UnassignedReason,
    },
    DepthLimitExceeded {
        max_depth: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnassignedReason {
    MissingClockPin,
    ConstClock(BitId),
    UndrivenClock(String),
    UndeclaredClockPort {
        port_name: String,
        bit_pos: u32,
    },
    CombinationalCycle(String),
    UnsupportedClockDriver {
        cell_type: String,
        cell_name: String,
    },
}

#[derive(Debug, Clone)]
pub struct ClockTreeAnalysis {
    pub flop_assignments: HashMap<CellId, ClockAssignStatus>,
    pub mem_port_assignments: HashMap<(CellId, bool, usize), ClockAssignStatus>,
    pub undeclared_clock_ports: BTreeSet<String>,
}

pub fn analyze_clock_tree(
    nl: &Netlist,
    domain_map: &DomainMap,
    max_depth: usize,
) -> ClockTreeAnalysis {
    let mut flop_assignments = HashMap::with_capacity(nl.flop_cells.len());
    let mut mem_port_assignments = HashMap::new();
    let mut undeclared_clock_ports = BTreeSet::new();

    for &cell_id in &nl.flop_cells {
        let cell = nl.cell(cell_id);
        let Some(ref ff) = cell.ff_info else {
            continue;
        };
        let status = match ff.clk_bit {
            None => ClockAssignStatus::Unassigned {
                reason: UnassignedReason::MissingClockPin,
            },
            Some(clk_bit) => trace_clock_bit(
                nl,
                domain_map,
                clk_bit,
                ff.clk_edge,
                max_depth,
                &mut undeclared_clock_ports,
            ),
        };
        flop_assignments.insert(cell_id, status);
    }

    for &cell_id in &nl.mem_cells {
        let cell = nl.cell(cell_id);
        let Some(ref mem) = cell.mem_info else {
            continue;
        };
        for pc in &mem.port_clocks {
            if !pc.clocked {
                continue;
            }
            let status = match pc.clk_bit {
                None => ClockAssignStatus::Unassigned {
                    reason: UnassignedReason::MissingClockPin,
                },
                Some(clk_bit) => trace_clock_bit(
                    nl,
                    domain_map,
                    clk_bit,
                    pc.clk_edge,
                    max_depth,
                    &mut undeclared_clock_ports,
                ),
            };
            mem_port_assignments.insert((cell_id, pc.is_write, pc.port_index), status);
        }
    }

    ClockTreeAnalysis {
        flop_assignments,
        mem_port_assignments,
        undeclared_clock_ports,
    }
}

#[derive(Default)]
struct TraceAccum {
    domains: Vec<DomainId>,
    effective_edge: Option<ClockEdge>,
    max_hops: usize,
    via_mux: bool,
    via_icg: bool,
    via_divider: bool,
    depth_exceeded: bool,
    last_failure: Option<UnassignedReason>,
}

pub(crate) fn trace_clock_bit(
    nl: &Netlist,
    domain_map: &DomainMap,
    clk_bit: BitId,
    edge: ClockEdge,
    max_depth: usize,
    undeclared_ports: &mut BTreeSet<String>,
) -> ClockAssignStatus {
    if clk_bit.is_const() {
        return ClockAssignStatus::Unassigned {
            reason: UnassignedReason::ConstClock(clk_bit),
        };
    }

    let mut acc = TraceAccum::default();
    let mut visited = BTreeSet::new();
    trace_recursive(
        nl,
        domain_map,
        clk_bit,
        edge,
        0,
        max_depth,
        false,
        false,
        false,
        &mut visited,
        &mut acc,
        undeclared_ports,
    );

    if acc.depth_exceeded {
        ClockAssignStatus::DepthLimitExceeded { max_depth }
    } else if let Some(reason) = acc.last_failure {
        ClockAssignStatus::Unassigned { reason }
    } else if !acc.domains.is_empty() {
        ClockAssignStatus::Assigned {
            domains: acc.domains,
            effective_edge: acc.effective_edge.unwrap_or(edge),
            hops: acc.max_hops,
            via_mux: acc.via_mux,
            via_icg: acc.via_icg,
            via_divider: acc.via_divider,
        }
    } else {
        ClockAssignStatus::Unassigned {
            reason: UnassignedReason::UndrivenClock(nl.bit_label(clk_bit)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn trace_recursive(
    nl: &Netlist,
    domain_map: &DomainMap,
    bit: BitId,
    edge: ClockEdge,
    depth: usize,
    max_depth: usize,
    via_mux: bool,
    via_icg: bool,
    via_divider: bool,
    visited: &mut BTreeSet<BitId>,
    acc: &mut TraceAccum,
    undeclared_ports: &mut BTreeSet<String>,
) {
    if bit.is_const() {
        return;
    }

    // Direct declared clock root hit (port or generated-clock net/pin)
    if let Some(doms) = domain_map.bit_to_clock_domains.get(&bit) {
        for &d in doms {
            if !acc.domains.contains(&d) {
                acc.domains.push(d);
            }
        }
        acc.effective_edge.get_or_insert(edge);
        acc.max_hops = acc.max_hops.max(depth);
        acc.via_mux |= via_mux;
        acc.via_icg |= via_icg;
        acc.via_divider |= via_divider;
        return;
    }

    if depth >= max_depth {
        acc.depth_exceeded = true;
        return;
    }
    if !visited.insert(bit) {
        acc.last_failure = Some(UnassignedReason::CombinationalCycle(nl.bit_label(bit)));
        return;
    }

    let Some(driver) = nl.driver_of(bit) else {
        acc.last_failure = Some(UnassignedReason::UndrivenClock(nl.bit_label(bit)));
        visited.remove(&bit);
        return;
    };

    match driver {
        BitDriver::Port { port_idx, bit_pos } => {
            let port = &nl.ports[port_idx as usize];
            let label = port.display_bit(bit_pos as usize);
            undeclared_ports.insert(label);
            acc.last_failure = Some(UnassignedReason::UndeclaredClockPort {
                port_name: port.name.clone(),
                bit_pos,
            });
        }
        BitDriver::CellOut {
            cell_id, bit_pos, ..
        } => {
            let cell = nl.cell(cell_id);
            match cell.kind {
                CellKind::Buf => {
                    if let Some(a) = cell.input_bits("A").and_then(|v| v.get(bit_pos as usize)) {
                        trace_recursive(
                            nl,
                            domain_map,
                            *a,
                            edge,
                            depth + 1,
                            max_depth,
                            via_mux,
                            via_icg,
                            via_divider,
                            visited,
                            acc,
                            undeclared_ports,
                        );
                    }
                }
                CellKind::Not => {
                    if let Some(a) = cell.input_bits("A").and_then(|v| v.get(bit_pos as usize)) {
                        trace_recursive(
                            nl,
                            domain_map,
                            *a,
                            edge.inverted(),
                            depth + 1,
                            max_depth,
                            via_mux,
                            via_icg,
                            via_divider,
                            visited,
                            acc,
                            undeclared_ports,
                        );
                    }
                }
                CellKind::Mux => {
                    let sel = cell.input_bits("S").and_then(|v| v.first().copied());
                    let pinned = sel.and_then(|s| eval_static_bit(nl, domain_map, s, 8));
                    let a_bit = cell
                        .input_bits("A")
                        .and_then(|v| v.get(bit_pos as usize))
                        .copied();
                    let b_bit = cell
                        .input_bits("B")
                        .and_then(|v| v.get(bit_pos as usize))
                        .copied();
                    // `S ? 1 : 0` (proc-generated enable decode) is a buffer/inverter of the select
                    if let (Some(av), Some(bv), Some(sb)) = (
                        a_bit.and_then(|b| b.const_bool()),
                        b_bit.and_then(|b| b.const_bool()),
                        sel,
                    ) {
                        if av != bv && pinned.is_none() {
                            trace_recursive(
                                nl,
                                domain_map,
                                sb,
                                if av { edge.inverted() } else { edge },
                                depth + 1,
                                max_depth,
                                via_mux,
                                via_icg,
                                via_divider,
                                visited,
                                acc,
                                undeclared_ports,
                            );
                        }
                        visited.remove(&bit);
                        return;
                    }
                    match pinned {
                        Some(false) => {
                            if let Some(ab) = a_bit {
                                trace_recursive(
                                    nl,
                                    domain_map,
                                    ab,
                                    edge,
                                    depth + 1,
                                    max_depth,
                                    via_mux,
                                    via_icg,
                                    via_divider,
                                    visited,
                                    acc,
                                    undeclared_ports,
                                );
                            }
                        }
                        Some(true) => {
                            if let Some(bb) = b_bit {
                                trace_recursive(
                                    nl,
                                    domain_map,
                                    bb,
                                    edge,
                                    depth + 1,
                                    max_depth,
                                    via_mux,
                                    via_icg,
                                    via_divider,
                                    visited,
                                    acc,
                                    undeclared_ports,
                                );
                            }
                        }
                        None => {
                            for leg in [a_bit, b_bit].into_iter().flatten() {
                                trace_recursive(
                                    nl,
                                    domain_map,
                                    leg,
                                    edge,
                                    depth + 1,
                                    max_depth,
                                    true,
                                    via_icg,
                                    via_divider,
                                    visited,
                                    acc,
                                    undeclared_ports,
                                );
                            }
                        }
                    }
                }
                CellKind::Pmux => {
                    let width = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1).max(1);
                    if let Some(a) = cell.input_bits("A").and_then(|v| v.get(bit_pos as usize)) {
                        trace_recursive(
                            nl,
                            domain_map,
                            *a,
                            edge,
                            depth + 1,
                            max_depth,
                            true,
                            via_icg,
                            via_divider,
                            visited,
                            acc,
                            undeclared_ports,
                        );
                    }
                    if let Some(b) = cell.input_bits("B") {
                        let lanes = b.len() / width;
                        for lane in 0..lanes {
                            if let Some(&leg) = b.get(lane * width + bit_pos as usize) {
                                trace_recursive(
                                    nl,
                                    domain_map,
                                    leg,
                                    edge,
                                    depth + 1,
                                    max_depth,
                                    true,
                                    via_icg,
                                    via_divider,
                                    visited,
                                    acc,
                                    undeclared_ports,
                                );
                            }
                        }
                    }
                }
                CellKind::And | CellKind::Or => {
                    // Integrated Clock Gating (ICG) or glitchless clock mux AND/OR stage: legs
                    // that reach a clock root are clock legs, the others are enables.
                    let mut legs = Vec::new();
                    for pin in ["A", "B"] {
                        if let Some(bits) = cell.input_bits(pin) {
                            if let Some(&b) = bits.get(bit_pos as usize).or_else(|| bits.first()) {
                                if !b.is_const() {
                                    legs.push(b);
                                }
                            }
                        }
                    }
                    trace_gating_legs(
                        nl,
                        domain_map,
                        &legs,
                        edge,
                        depth,
                        max_depth,
                        via_mux,
                        via_divider,
                        visited,
                        acc,
                        undeclared_ports,
                    );
                }
                kind if kind.is_latch() => {
                    // Latch on the clock path: the leg carrying a clock passes through (ICG-style
                    // gate), the other leg is an enable.
                    let mut legs = Vec::new();
                    if let Some(ref li) = cell.latch_info {
                        if let Some(&d) = li.d_bits.get(bit_pos as usize) {
                            legs.push(d);
                        }
                        if let Some(en) = li.en_bit {
                            legs.push(en);
                        }
                    }
                    trace_gating_legs(
                        nl,
                        domain_map,
                        &legs,
                        edge,
                        depth,
                        max_depth,
                        via_mux,
                        via_divider,
                        visited,
                        acc,
                        undeclared_ports,
                    );
                }
                kind if kind.is_flop() => {
                    // RTL clock divider FF: follow the divider's own CLK pin.
                    if let Some(ref ff) = cell.ff_info {
                        if let Some(parent_clk) = ff.clk_bit {
                            trace_recursive(
                                nl,
                                domain_map,
                                parent_clk,
                                edge,
                                depth + 1,
                                max_depth,
                                via_mux,
                                via_icg,
                                true,
                                visited,
                                acc,
                                undeclared_ports,
                            );
                        }
                    }
                }
                CellKind::Blackbox => {
                    // Check common clock buffer / ICG / PLL cell input pins (`I`, `CLK`, `CLKIN`, `clk_i`).
                    let mut traced = false;
                    for (pin_name, bits) in &cell.inputs {
                        let lower = pin_name.to_ascii_lowercase();
                        if matches!(
                            lower.as_str(),
                            "clk" | "clk_i" | "clkin" | "clk_in" | "i" | "cp" | "ck"
                        ) {
                            if let Some(&b) = bits.first() {
                                traced = true;
                                trace_recursive(
                                    nl,
                                    domain_map,
                                    b,
                                    edge,
                                    depth + 1,
                                    max_depth,
                                    via_mux,
                                    true,
                                    via_divider,
                                    visited,
                                    acc,
                                    undeclared_ports,
                                );
                            }
                        }
                    }
                    if !traced {
                        acc.last_failure = Some(UnassignedReason::UnsupportedClockDriver {
                            cell_type: cell.type_name.clone(),
                            cell_name: cell.name.clone(),
                        });
                    }
                }
                _ => {
                    acc.last_failure = Some(UnassignedReason::UnsupportedClockDriver {
                        cell_type: cell.type_name.clone(),
                        cell_name: cell.name.clone(),
                    });
                }
            }
        }
    }

    visited.remove(&bit);
}

#[allow(clippy::too_many_arguments)]
fn trace_gating_legs(
    nl: &Netlist,
    domain_map: &DomainMap,
    legs: &[BitId],
    edge: ClockEdge,
    depth: usize,
    max_depth: usize,
    via_mux: bool,
    via_divider: bool,
    visited: &mut BTreeSet<BitId>,
    acc: &mut TraceAccum,
    undeclared_ports: &mut BTreeSet<String>,
) {
    let mut probes = Vec::new();
    for &leg in legs {
        let mut sub = TraceAccum::default();
        let mut sub_ports = BTreeSet::new();
        trace_recursive(
            nl,
            domain_map,
            leg,
            edge,
            depth + 1,
            max_depth,
            via_mux,
            true,
            via_divider,
            visited,
            &mut sub,
            &mut sub_ports,
        );
        probes.push((sub, sub_ports));
    }
    let any_clock = probes.iter().any(|(p, _)| !p.domains.is_empty());
    for (sub, ports) in probes {
        if any_clock && sub.domains.is_empty() {
            continue;
        }
        for d in sub.domains {
            if !acc.domains.contains(&d) {
                acc.domains.push(d);
            }
        }
        if acc.effective_edge.is_none() {
            acc.effective_edge = sub.effective_edge;
        }
        acc.max_hops = acc.max_hops.max(sub.max_hops);
        acc.via_mux |= sub.via_mux;
        acc.via_icg |= sub.via_icg;
        acc.via_divider |= sub.via_divider;
        acc.depth_exceeded |= sub.depth_exceeded;
        if sub.last_failure.is_some() {
            acc.last_failure = sub.last_failure;
        }
        undeclared_ports.extend(ports);
    }
}

/// Evaluate a bit statically if it is a constant or pinned via `set_case_analysis`
/// (propagating through `$buf` and `$not`).
pub fn eval_static_bit(
    nl: &Netlist,
    domain_map: &DomainMap,
    bit: BitId,
    budget: usize,
) -> Option<bool> {
    if let Some(b) = bit.const_bool() {
        return Some(b);
    }
    if let Some(&v) = domain_map.case_analysis.get(&bit) {
        return Some(v);
    }
    if budget == 0 {
        return None;
    }
    match nl.driver_of(bit)? {
        BitDriver::CellOut {
            cell_id, bit_pos, ..
        } => {
            let cell = nl.cell(cell_id);
            match cell.kind {
                CellKind::Buf if cell.input_bits("A")?.len() == cell.output_bits("Y")?.len() => {
                    let a = *cell.input_bits("A")?.get(bit_pos as usize)?;
                    eval_static_bit(nl, domain_map, a, budget - 1)
                }
                CellKind::Not if cell.input_bits("A")?.len() == cell.output_bits("Y")?.len() => {
                    let a = *cell.input_bits("A")?.get(bit_pos as usize)?;
                    eval_static_bit(nl, domain_map, a, budget - 1).map(|v| !v)
                }
                _ if cell.type_name == "$logic_not" => {
                    if bit_pos > 0 {
                        return Some(false);
                    }
                    let a_bits = cell.input_bits("A")?;
                    if a_bits.is_empty() {
                        return None;
                    }
                    let mut all_zero = true;
                    for &ab in a_bits {
                        match eval_static_bit(nl, domain_map, ab, budget - 1) {
                            Some(true) => return Some(false),
                            Some(false) => {}
                            None => all_zero = false,
                        }
                    }
                    all_zero.then_some(true)
                }
                _ => None,
            }
        }
        BitDriver::Port { .. } => None,
    }
}
