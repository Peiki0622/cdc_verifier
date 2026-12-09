//! Object-level SDC timing exceptions (`set_false_path` with cell/pin/port/net endpoints or
//! `-through`) resolved to netlist bits, used to exempt specific crossings from CDC rules.
//!
//! Clock-to-clock false paths are *not* handled here: they only declare the clock pair
//! asynchronous (see `DomainMap`), so the crossing must still be synchronized.

use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist};
use crate::setup::domain_map::{DomainId, DomainMap};
use crate::setup::sdc::{SdcConstraints, TargetExpr};
use crate::structural::sync_detect::peel_hold_mux;
use globset::Glob;
use std::collections::HashSet;

#[derive(Debug, Clone, Default)]
struct Endpoints {
    bits: HashSet<BitId>,
    cell_lanes: HashSet<(CellId, usize)>,
    lanes: HashSet<(CellId, usize)>,
    data_pin_lanes: HashSet<(CellId, usize)>,
    ctrl_pin_bits: HashSet<(CellId, usize, BitId)>,
    explicit_cells: HashSet<CellId>,
    cells: HashSet<CellId>,
    doms: HashSet<DomainId>,
    has_objects: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeqPinLeaf {
    OutQ,
    DataD,
    Enable,
    SyncReset,
    ClockOrAsyncReset,
}

#[derive(Debug, Clone)]
struct Through {
    bits: HashSet<BitId>,
    /// Ports / flop outputs upstream of (or equal to) the through points.
    up: HashSet<BitId>,
    /// Sequential cells downstream of the through points.
    down: HashSet<CellId>,
}

#[derive(Debug, Clone)]
pub struct PathException {
    pub line: usize,
    from: Option<Endpoints>,
    to: Option<Endpoints>,
    through: Vec<Through>,
}

#[derive(Debug, Clone, Default)]
pub struct PathExceptions {
    pub items: Vec<PathException>,
}

impl PathExceptions {
    pub fn build(nl: &Netlist, dm: &DomainMap, sdc: Option<&SdcConstraints>) -> Self {
        let Some(sdc) = sdc else {
            return Self::default();
        };
        let mut items = Vec::new();
        for fp in &sdc.false_paths {
            if fp.through.len() > 1 {
                continue;
            }
            let from = fp.from.as_ref().map(|e| resolve(nl, dm, e, true));
            let to = fp.to.as_ref().map(|e| resolve(nl, dm, e, false));
            let object_level = from.as_ref().map(|e| e.has_objects).unwrap_or(false)
                || to.as_ref().map(|e| e.has_objects).unwrap_or(false)
                || !fp.through.is_empty();
            if !object_level {
                continue;
            }
            let through = fp
                .through
                .iter()
                .map(|e| {
                    let bits = resolve(nl, dm, e, true).bits;
                    let up = upstream_sources(nl, &bits);
                    let down = downstream_cells(nl, &bits);
                    Through { bits, up, down }
                })
                .collect();
            items.push(PathException {
                line: fp.line,
                from,
                to,
                through,
            });
        }
        Self { items }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Return the SDC line number if every path of `src_bit (src_dom) -> dst_cell/dst_lane/dst_bit (dst_dom)`
    /// is covered by an object-level `set_false_path`.
    #[allow(clippy::too_many_arguments)]
    pub fn exempt_line(
        &self,
        nl: &Netlist,
        src_bit: Option<BitId>,
        src_dom: DomainId,
        dst_cell: CellId,
        dst_lane: Option<usize>,
        is_data_pin: bool,
        dst_bit: Option<BitId>,
        dst_dom: DomainId,
    ) -> Option<usize> {
        self.items.iter().find_map(|x| {
            let from_ok = match &x.from {
                None => true,
                Some(e) => {
                    e.doms.contains(&src_dom)
                        || src_bit.map(|b| e.bits.contains(&b)).unwrap_or(false)
                }
            };
            let to_ok = match &x.to {
                None => true,
                Some(e) => {
                    e.doms.contains(&dst_dom)
                        || e.cells.contains(&dst_cell)
                        || dst_bit.is_some_and(|b| e.bits.contains(&b))
                        || dst_lane.is_some_and(|lane| {
                            e.lanes.contains(&(dst_cell, lane))
                                || (is_data_pin && e.data_pin_lanes.contains(&(dst_cell, lane)))
                                || (!is_data_pin
                                    && dst_bit.is_some_and(|b| {
                                        e.ctrl_pin_bits.contains(&(dst_cell, lane, b))
                                    }))
                        })
                        || (dst_lane.is_none()
                            && !is_data_pin
                            && dst_bit.is_some_and(|b| {
                                let w = seq_q_width(nl, dst_cell);
                                w > 0
                                    && (0..w).all(|lane| {
                                        e.lanes.contains(&(dst_cell, lane))
                                            || e.ctrl_pin_bits.contains(&(dst_cell, lane, b))
                                    })
                            }))
                }
            };
            let thr_ok = x.through.iter().all(|t| {
                let Some(src) = src_bit else {
                    return false;
                };
                t.up.contains(&src)
                    && t.down.contains(&dst_cell)
                    && match dst_bit {
                        Some(db) => !reaches_without_through(nl, src, db, &t.bits),
                        None => dst_cell_data_inputs(nl, dst_cell)
                            .into_iter()
                            .all(|db| !reaches_without_through(nl, src, db, &t.bits)),
                    }
            });
            (from_ok && to_ok && thr_ok).then_some(x.line)
        })
    }

    /// Is every path of `src_bit (src_dom) -> dst_cell/dst_lane/dst_bit (dst_dom)` covered by an object-level false path?
    #[allow(clippy::too_many_arguments)]
    pub fn exempt(
        &self,
        nl: &Netlist,
        src_bit: Option<BitId>,
        src_dom: DomainId,
        dst_cell: CellId,
        dst_lane: Option<usize>,
        is_data_pin: bool,
        dst_bit: Option<BitId>,
        dst_dom: DomainId,
    ) -> bool {
        self.exempt_line(
            nl,
            src_bit,
            src_dom,
            dst_cell,
            dst_lane,
            is_data_pin,
            dst_bit,
            dst_dom,
        )
        .is_some()
    }
}

fn split_seq_pin_leaf(pat: &str, is_pin: bool) -> (String, Option<SeqPinLeaf>) {
    let p = pat.trim().trim_matches('{').trim_matches('}');
    if is_pin {
        if let Some(idx) = p.rfind('/') {
            let leaf_role = match &p[idx + 1..] {
                "Q" | "QN" => Some(SeqPinLeaf::OutQ),
                "D" => Some(SeqPinLeaf::DataD),
                "CE" | "EN" => Some(SeqPinLeaf::Enable),
                "R" | "S" | "SRST" => Some(SeqPinLeaf::SyncReset),
                "C" | "CK" | "CLK" | "CLR" | "PRE" | "ARST" | "ALOAD" => {
                    Some(SeqPinLeaf::ClockOrAsyncReset)
                }
                _ => None,
            };
            if leaf_role.is_some() {
                return (normalize_object_pattern(&p[..idx]), leaf_role);
            }
        }
    }
    (normalize_object_pattern(p), None)
}

/// Normalize a Vivado/DC-style object name to the flattened netlist naming convention.
fn normalize_object_pattern(pat: &str) -> String {
    let mut p = pat
        .trim()
        .trim_matches('{')
        .trim_matches('}')
        .replace('/', ".");
    // strip synthesis register suffix `_reg` (before an optional bit selector / glob)
    let (base, sel) = match p.find(['[', '*']) {
        Some(i) => (p[..i].to_string(), p[i..].to_string()),
        None => (p.clone(), String::new()),
    };
    if let Some(b) = base.strip_suffix("_reg") {
        p = format!("{b}{sel}");
    }
    p
}

fn match_net_bits(nl: &Netlist, pat: &str) -> HashSet<BitId> {
    let (base, sel) = super::domain_map::split_bit_selector(pat);
    let mut out = HashSet::new();
    let Ok(g) = Glob::new(base) else {
        return out;
    };
    let m = g.compile_matcher();
    for ((name, bits), &(off, upto)) in nl.netnames.iter().zip(&nl.netname_ranges) {
        if !m.is_match(name) {
            continue;
        }
        out.extend(
            super::domain_map::select_hdl_bits(bits, off, upto, &sel)
                .into_iter()
                .filter(|b| !b.is_const()),
        );
    }
    out
}

fn resolve(nl: &Netlist, dm: &DomainMap, e: &TargetExpr, as_source: bool) -> Endpoints {
    let mut ep = Endpoints::default();
    resolve_into(nl, dm, e, as_source, &mut ep);
    ep
}

fn resolve_into(nl: &Netlist, dm: &DomainMap, e: &TargetExpr, as_source: bool, ep: &mut Endpoints) {
    match e {
        TargetExpr::Clocks(pats) => {
            for p in pats {
                if let Ok(g) = Glob::new(p) {
                    let m = g.compile_matcher();
                    for d in &dm.domains {
                        if m.is_match(&d.name) {
                            ep.doms.insert(d.id);
                        }
                    }
                }
            }
        }
        TargetExpr::AllClocks => ep.doms.extend(dm.domains.iter().map(|d| d.id)),
        TargetExpr::Ports(pats) => {
            ep.has_objects = true;
            for p in pats {
                ep.bits.extend(
                    super::domain_map::match_port_pattern(nl, p, None)
                        .into_iter()
                        .map(|(b, _)| b),
                );
            }
            recompute_cells_and_lanes(nl, ep);
        }
        TargetExpr::Cells(pats)
        | TargetExpr::Pins(pats)
        | TargetExpr::Nets(pats)
        | TargetExpr::Raw(pats) => {
            ep.has_objects = true;
            let is_pin = matches!(e, TargetExpr::Pins(_) | TargetExpr::Raw(_));
            let is_cell_expr = matches!(e, TargetExpr::Cells(_));
            let is_net_expr = matches!(e, TargetExpr::Nets(_));
            for p in pats {
                let (norm, pin_leaf) = split_seq_pin_leaf(p, is_pin);
                match pin_leaf {
                    None => {
                        if as_source || is_net_expr {
                            ep.bits.extend(match_net_bits(nl, &norm));
                            if !as_source {
                                ep.bits.extend(match_net_bits(nl, &p.replace('/', ".")));
                            }
                        } else if is_cell_expr {
                            ep.cell_lanes.extend(match_seq_q_lanes(nl, &norm));
                        } else {
                            let seq_lanes = match_seq_q_lanes(nl, &norm);
                            if !seq_lanes.is_empty() {
                                ep.cell_lanes.extend(seq_lanes);
                            } else {
                                ep.bits.extend(match_net_bits(nl, &norm));
                                ep.bits.extend(match_net_bits(nl, &p.replace('/', ".")));
                            }
                        }
                    }
                    Some(SeqPinLeaf::OutQ) => {
                        if as_source {
                            ep.bits.extend(match_net_bits(nl, &norm));
                        }
                    }
                    Some(SeqPinLeaf::DataD) => {
                        if !as_source {
                            for (cid, lane) in match_seq_q_lanes(nl, &norm) {
                                ep.data_pin_lanes.insert((cid, lane));
                            }
                        }
                    }
                    Some(SeqPinLeaf::Enable) => {
                        if !as_source {
                            for (cid, lane) in match_seq_q_lanes(nl, &norm) {
                                for eb in peel_hold_mux(nl, cid, lane).enable_bits {
                                    ep.ctrl_pin_bits.insert((cid, lane, eb));
                                }
                            }
                        }
                    }
                    Some(SeqPinLeaf::SyncReset) => {
                        if !as_source {
                            for (cid, lane) in match_seq_q_lanes(nl, &norm) {
                                for sb in peel_hold_mux(nl, cid, lane).srst_bits {
                                    ep.ctrl_pin_bits.insert((cid, lane, sb));
                                }
                            }
                        }
                    }
                    Some(SeqPinLeaf::ClockOrAsyncReset) => {}
                }
                if is_cell_expr
                    && matches!(
                        super::domain_map::split_bit_selector(&norm).1,
                        super::domain_map::BitSelector::All
                    )
                {
                    if let Ok(g) = Glob::new(&norm) {
                        let m = g.compile_matcher();
                        for (idx, cell) in nl.cells.iter().enumerate() {
                            if seq_q_width(nl, CellId(idx as u32)) == 0
                                && (m.is_match(cell.name.trim_start_matches('\\'))
                                    || cell
                                        .parameters
                                        .get("MEMID")
                                        .is_some_and(|id| m.is_match(id.trim_start_matches('\\'))))
                            {
                                ep.explicit_cells.insert(CellId(idx as u32));
                            }
                        }
                    }
                }
            }
            recompute_cells_and_lanes(nl, ep);
        }
        TargetExpr::AddCollection(a, b) => {
            let mut lhs = Endpoints::default();
            let mut rhs = Endpoints::default();
            resolve_into(nl, dm, a, as_source, &mut lhs);
            resolve_into(nl, dm, b, as_source, &mut rhs);
            ep.bits.extend(lhs.bits);
            ep.bits.extend(rhs.bits);
            ep.cell_lanes.extend(lhs.cell_lanes);
            ep.cell_lanes.extend(rhs.cell_lanes);
            ep.data_pin_lanes.extend(lhs.data_pin_lanes);
            ep.data_pin_lanes.extend(rhs.data_pin_lanes);
            ep.ctrl_pin_bits.extend(lhs.ctrl_pin_bits);
            ep.ctrl_pin_bits.extend(rhs.ctrl_pin_bits);
            ep.explicit_cells.extend(lhs.explicit_cells);
            ep.explicit_cells.extend(rhs.explicit_cells);
            ep.doms.extend(lhs.doms);
            ep.doms.extend(rhs.doms);
            ep.has_objects |= lhs.has_objects | rhs.has_objects;
            recompute_cells_and_lanes(nl, ep);
        }
        TargetExpr::RemoveCollection(a, b) => {
            let mut keep = Endpoints::default();
            resolve_into(nl, dm, a, as_source, &mut keep);
            let rem = resolve(nl, dm, b, as_source);
            keep.bits.retain(|x| !rem.bits.contains(x));
            keep.cell_lanes.retain(|&(cid, lane)| {
                !rem.cells.contains(&cid) && !rem.lanes.contains(&(cid, lane))
            });
            keep.data_pin_lanes.retain(|&(cid, lane)| {
                !rem.cells.contains(&cid)
                    && !rem.lanes.contains(&(cid, lane))
                    && !rem.data_pin_lanes.contains(&(cid, lane))
            });
            keep.ctrl_pin_bits.retain(|&(cid, lane, b)| {
                !rem.cells.contains(&cid)
                    && !rem.lanes.contains(&(cid, lane))
                    && !rem.bits.contains(&b)
                    && !rem.ctrl_pin_bits.contains(&(cid, lane, b))
            });
            keep.explicit_cells.retain(|x| !rem.cells.contains(x));
            keep.doms.retain(|x| !rem.doms.contains(x));
            recompute_cells_and_lanes(nl, &mut keep);
            ep.bits.extend(keep.bits);
            ep.cell_lanes.extend(keep.cell_lanes);
            ep.data_pin_lanes.extend(keep.data_pin_lanes);
            ep.ctrl_pin_bits.extend(keep.ctrl_pin_bits);
            ep.explicit_cells.extend(keep.explicit_cells);
            ep.doms.extend(keep.doms);
            ep.has_objects |= keep.has_objects;
            recompute_cells_and_lanes(nl, ep);
        }
        TargetExpr::AllInputs | TargetExpr::AllOutputs => {
            ep.has_objects = true;
        }
        TargetExpr::Unsupported(_) => {}
    }
}

fn match_seq_q_lanes(nl: &Netlist, pat: &str) -> Vec<(CellId, usize)> {
    let mut out = Vec::new();
    for b in match_net_bits(nl, pat) {
        if let Some(BitDriver::CellOut {
            cell_id,
            pin_idx,
            bit_pos,
        }) = nl.driver_of(b)
        {
            let c = nl.cell(cell_id);
            if c.kind.is_sequential()
                && c.outputs
                    .get(pin_idx as usize)
                    .is_some_and(|(n, _)| n == "Q")
            {
                out.push((cell_id, bit_pos as usize));
            }
        }
    }
    out
}

fn seq_q_width(nl: &Netlist, cid: CellId) -> usize {
    nl.cell(cid)
        .outputs
        .iter()
        .find(|(n, _)| n == "Q")
        .map(|(_, v)| v.len())
        .unwrap_or(0)
}

/// Map resolved bits to per-lane `(CellId, lane)` endpoints and promote sequential cells to
/// whole-cell matches only when all of their `Q` lanes are covered.
fn recompute_cells_and_lanes(nl: &Netlist, ep: &mut Endpoints) {
    ep.lanes = ep.cell_lanes.clone();
    ep.cells = ep.explicit_cells.clone();
    let mut candidate_seq: HashSet<CellId> = ep.cell_lanes.iter().map(|&(cid, _)| cid).collect();
    for &b in &ep.bits {
        if let Some(BitDriver::CellOut {
            cell_id,
            pin_idx,
            bit_pos,
        }) = nl.driver_of(b)
        {
            let c = nl.cell(cell_id);
            if c.kind.is_sequential()
                && c.outputs
                    .get(pin_idx as usize)
                    .is_some_and(|(n, _)| n == "Q")
            {
                ep.lanes.insert((cell_id, bit_pos as usize));
                candidate_seq.insert(cell_id);
            }
        }
        for s in nl.sinks_of(b) {
            let c = nl.cell(s.cell_id);
            if c.kind.is_sequential()
                && c.inputs
                    .get(s.pin_idx as usize)
                    .is_some_and(|(n, _)| n == "D")
            {
                ep.lanes.insert((s.cell_id, s.bit_pos as usize));
                candidate_seq.insert(s.cell_id);
            }
        }
    }
    for cid in candidate_seq {
        let q_width = seq_q_width(nl, cid);
        if q_width > 0 && (0..q_width).all(|lane| ep.lanes.contains(&(cid, lane))) {
            ep.cells.insert(cid);
        }
    }
}

fn dst_cell_data_inputs(nl: &Netlist, cell_id: CellId) -> Vec<BitId> {
    let mut out = Vec::new();
    for (pin, bits) in &nl.cell(cell_id).inputs {
        if !matches!(
            pin.as_str(),
            "CLK" | "C" | "ARST" | "ALOAD" | "SET" | "CLR" | "R" | "S" | "L"
        ) {
            out.extend(bits.iter().copied());
        }
    }
    out
}

fn parse_cell_param_usize(cell: &crate::ir::netlist::Cell, key: &str, default: usize) -> usize {
    cell.parameters
        .get(key)
        .and_then(|v| crate::ir::netlist::parse_yosys_bitstring_u64(v))
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn reaches_without_through(
    nl: &Netlist,
    src: BitId,
    dst_entry: BitId,
    cut: &HashSet<BitId>,
) -> bool {
    let mut stack = vec![dst_entry];
    let mut seen = HashSet::new();
    while let Some(b) = stack.pop() {
        if b.is_const() || cut.contains(&b) || !seen.insert(b) {
            continue;
        }
        if b == src {
            return true;
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(b)
        else {
            continue;
        };
        let cell = nl.cell(cell_id);
        if cell.kind.is_memory() {
            if let Some(ref mem) = cell.mem_info {
                if cell.kind == CellKind::MemRdV2
                    && mem.port_clocks.first().is_some_and(|pc| !pc.clocked)
                {
                    for pin in ["ADDR", "EN"] {
                        if let Some(in_bits) = cell.input_bits(pin) {
                            stack.extend(in_bits.iter().copied());
                        }
                    }
                } else if cell.kind == CellKind::MemV2 {
                    let w = parse_cell_param_usize(cell, "WIDTH", 1).max(1);
                    let abits = parse_cell_param_usize(cell, "ABITS", 0);
                    let rport = (bit_pos as usize) / w;
                    let unclocked = mem
                        .port_clocks
                        .iter()
                        .find(|p| !p.is_write && p.port_index == rport)
                        .is_some_and(|p| !p.clocked);
                    if unclocked {
                        if let Some(rd_addr) = cell.input_bits("RD_ADDR") {
                            stack.extend(rd_addr.iter().skip(rport * abits).take(abits).copied());
                        }
                    }
                }
            }
            continue;
        }
        if !cell.kind.is_combinational() {
            continue;
        }
        let out_width = cell.output_bits("Y").map(|y| y.len()).unwrap_or(1);
        let bp = bit_pos as usize;
        for (pin_name, in_bits) in &cell.inputs {
            let bitwise = (matches!(
                cell.kind,
                CellKind::Buf
                    | CellKind::Not
                    | CellKind::And
                    | CellKind::Or
                    | CellKind::Xor
                    | CellKind::Bwmux
            ) || (cell.kind == CellKind::Mux && pin_name != "S"))
                && in_bits.len() == out_width;
            if bitwise {
                if let Some(&ib) = in_bits.get(bp) {
                    stack.push(ib);
                }
            } else if (cell.kind == CellKind::Bmux && pin_name == "A")
                || (cell.kind == CellKind::Pmux && pin_name == "B")
            {
                let lanes = in_bits.len() / out_width.max(1);
                for lane in 0..lanes {
                    if let Some(&ib) = in_bits.get(lane * out_width + bp) {
                        stack.push(ib);
                    }
                }
            } else {
                stack.extend(in_bits.iter().copied());
            }
        }
    }
    false
}

fn upstream_sources(nl: &Netlist, start: &HashSet<BitId>) -> HashSet<BitId> {
    let mut out = HashSet::new();
    let mut stack: Vec<BitId> = start.iter().copied().collect();
    let mut seen = HashSet::new();
    while let Some(b) = stack.pop() {
        if b.is_const() || !seen.insert(b) || seen.len() > 100_000 {
            continue;
        }
        match nl.driver_of(b) {
            Some(BitDriver::CellOut { cell_id, .. })
                if nl.cell(cell_id).kind.is_combinational() =>
            {
                for (_, ins) in &nl.cell(cell_id).inputs {
                    stack.extend(ins.iter().copied());
                }
            }
            Some(_) => {
                out.insert(b);
            }
            None => {}
        }
    }
    out
}

fn downstream_cells(nl: &Netlist, start: &HashSet<BitId>) -> HashSet<CellId> {
    let mut out = HashSet::new();
    let mut stack: Vec<BitId> = start.iter().copied().collect();
    let mut seen = HashSet::new();
    while let Some(b) = stack.pop() {
        if b.is_const() || !seen.insert(b) || seen.len() > 100_000 {
            continue;
        }
        for s in nl.sinks_of(b) {
            let c = nl.cell(s.cell_id);
            if c.kind.is_combinational() {
                for (_, outs) in &c.outputs {
                    stack.extend(outs.iter().copied());
                }
            } else {
                out.insert(s.cell_id);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{normalize_object_pattern, split_seq_pin_leaf, SeqPinLeaf};

    #[test]
    fn normalizes_vendor_names() {
        assert_eq!(
            normalize_object_pattern("u_cfg/mode_q_reg*"),
            "u_cfg.mode_q*"
        );
        assert_eq!(normalize_object_pattern("en_dst_reg"), "en_dst");
        assert_eq!(normalize_object_pattern("a_reg[3]"), "a[3]");
        assert_eq!(
            split_seq_pin_leaf("u_cfg/enable_q_reg/Q", true),
            ("u_cfg.enable_q".into(), Some(SeqPinLeaf::OutQ))
        );
        assert_eq!(
            split_seq_pin_leaf("u_cfg/dst_reg/EN", true),
            ("u_cfg.dst".into(), Some(SeqPinLeaf::Enable))
        );
        assert_eq!(
            split_seq_pin_leaf("u_bridge/cfg_o", true),
            ("u_bridge.cfg_o".into(), None)
        );
    }
}
