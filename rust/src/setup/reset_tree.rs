//! Reset-tree tracer supporting `$adff`/`$adffe` (`ARST`), `$aldff`/`$aldffe` (`ALOAD`+`AD`),
//! `$sdff*` (`SRST`), and async-assert/sync-deassert reset synchronizer detection.

use crate::ir::netlist::{BitDriver, BitId, CellId, CellKind, Netlist};
use crate::setup::clock_tree::{eval_static_bit, ClockAssignStatus, ClockTreeAnalysis};
use crate::setup::domain_map::DomainMap;
use std::collections::{BTreeSet, HashMap, HashSet};

pub const DEFAULT_BUF_NOT_HOPS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetKind {
    None,
    Sync {
        source: String,
        active_low: bool,
    },
    Async {
        source: String,
        active_low: bool,
        synchronized_release: bool,
        comb_driven: bool,
        /// True when an `$aldff`/`$aldffe` has non-constant `AD` (async data load rather than reset).
        non_const_aload_data: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ResetSyncChain {
    pub raw_reset_source: String,
    /// Root bit of the shared asynchronous reset of all stages (after buf/not peeling).
    pub raw_reset_bit: BitId,
    pub stages: Vec<CellId>,
    /// Stage flop bits, head first.
    pub stage_bits: Vec<(CellId, u32)>,
    /// Asynchronous control pin (`ARST`/`ALOAD`/`CLR`/`SET`) implementing the chain on each `stage_bits` entry.
    pub stage_pins: Vec<&'static str>,
    pub output_bit: BitId,
    /// True when the head stage's constant `D` equals its reset assertion value (chain never deasserts).
    pub deassert_stuck: bool,
}

#[derive(Debug, Clone)]
pub struct ResetTreeAnalysis {
    pub flop_resets: HashMap<CellId, ResetKind>,
    pub reset_sync_chains: Vec<ResetSyncChain>,
}

pub fn analyze_reset_tree(
    nl: &Netlist,
    domain_map: &DomainMap,
    clock_tree: &ClockTreeAnalysis,
) -> ResetTreeAnalysis {
    let mut flop_resets = HashMap::with_capacity(nl.flop_cells.len());
    let mut candidates = Vec::new();
    for &cell_id in &nl.flop_cells {
        if let Some(ref ff) = nl.cell(cell_id).ff_info {
            for &qb in &ff.q_bits {
                if !qb.is_const() {
                    if let Some(chain) =
                        detect_reset_sync_chain(nl, domain_map, clock_tree, cell_id, qb)
                    {
                        candidates.push(chain);
                    }
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.stage_bits.len().cmp(&a.stage_bits.len()));
    let mut reset_sync_chains = Vec::new();
    let mut claimed_bits = BTreeSet::new();
    for ch in candidates {
        let Some(&tail) = ch.stage_bits.last() else {
            continue;
        };
        if claimed_bits.contains(&tail) {
            continue;
        }
        for &sb in &ch.stage_bits {
            claimed_bits.insert(sb);
        }
        reset_sync_chains.push(ch);
    }

    for &cell_id in &nl.flop_cells {
        let cell = nl.cell(cell_id);
        let Some(ref ff) = cell.ff_info else {
            continue;
        };

        let active_ctrl = |bit: BitId, active_high: bool| -> bool {
            eval_static_bit(nl, domain_map, bit, 8) != Some(!active_high)
        };
        let active_sr_ctrl = ff
            .clr_bits
            .iter()
            .copied()
            .filter(|&b| active_ctrl(b, ff.clr_active_high))
            .map(|b| (b, ff.clr_active_high))
            .chain(
                ff.set_bits
                    .iter()
                    .copied()
                    .filter(|&b| active_ctrl(b, ff.set_active_high))
                    .map(|b| (b, ff.set_active_high)),
            )
            .collect::<Vec<_>>();
        let chosen_sr = active_sr_ctrl
            .iter()
            .copied()
            .find(|&(b, hi)| peel_ctrl_root(nl, domain_map, b, hi, true).is_some())
            .or_else(|| active_sr_ctrl.first().copied());

        if let Some(arst_bit) = ff
            .async_rst_bit
            .filter(|&b| active_ctrl(b, ff.async_rst_active_high))
        {
            let non_const_aload_data =
                ff.is_aload && ff.aload_data_bits.iter().any(|b| !b.is_const());
            let traced = trace_reset_source(nl, domain_map, clock_tree, arst_bit, 16);
            let active_low = (!ff.async_rst_active_high) ^ traced.inverted;

            flop_resets.insert(
                cell_id,
                ResetKind::Async {
                    source: traced.source_name,
                    active_low,
                    synchronized_release: traced.is_sync_release,
                    comb_driven: traced.comb_driven,
                    non_const_aload_data,
                },
            );
        } else if let Some((sr_bit, sr_active_high)) = chosen_sr {
            let traced = trace_reset_source(nl, domain_map, clock_tree, sr_bit, 16);
            let active_low = (!sr_active_high) ^ traced.inverted;
            flop_resets.insert(
                cell_id,
                ResetKind::Async {
                    source: traced.source_name,
                    active_low,
                    synchronized_release: traced.is_sync_release,
                    comb_driven: traced.comb_driven,
                    non_const_aload_data: false,
                },
            );
        } else if let Some(srst_bit) = ff
            .sync_rst_bit
            .filter(|&b| active_ctrl(b, ff.sync_rst_active_high))
        {
            let traced = trace_reset_source(nl, domain_map, clock_tree, srst_bit, 16);
            flop_resets.insert(
                cell_id,
                ResetKind::Sync {
                    source: traced.source_name,
                    active_low: (!ff.sync_rst_active_high) ^ traced.inverted,
                },
            );
        } else {
            flop_resets.insert(cell_id, ResetKind::None);
        }
    }

    ResetTreeAnalysis {
        flop_resets,
        reset_sync_chains,
    }
}

struct ResetTrace {
    source_name: String,
    is_sync_release: bool,
    comb_driven: bool,
    inverted: bool,
}

fn trace_reset_source(
    nl: &Netlist,
    domain_map: &DomainMap,
    clock_tree: &ClockTreeAnalysis,
    start_bit: BitId,
    max_depth: usize,
) -> ResetTrace {
    let mut bit = start_bit;
    let mut depth = 0;
    let mut inv = false;

    while depth < max_depth {
        if bit.is_const() {
            return ResetTrace {
                source_name: nl.bit_label(bit),
                is_sync_release: false,
                comb_driven: false,
                inverted: inv,
            };
        }
        if let Some(decl) = domain_map.declared_resets.get(&bit) {
            return ResetTrace {
                source_name: decl.name.clone(),
                is_sync_release: decl.sync_release,
                comb_driven: false,
                inverted: inv,
            };
        }

        let Some(driver) = nl.driver_of(bit) else {
            return ResetTrace {
                source_name: nl.bit_label(bit),
                is_sync_release: false,
                comb_driven: false,
                inverted: inv,
            };
        };

        match driver {
            BitDriver::Port { port_idx, bit_pos } => {
                let port = &nl.ports[port_idx as usize];
                let name = port.display_bit(bit_pos as usize);
                return ResetTrace {
                    source_name: name,
                    is_sync_release: false,
                    comb_driven: false,
                    inverted: inv,
                };
            }
            BitDriver::CellOut {
                cell_id, bit_pos, ..
            } => {
                let cell = nl.cell(cell_id);
                match cell.kind {
                    CellKind::Buf | CellKind::Not => {
                        if let Some(&a) = cell.input_bits("A").and_then(|v| v.get(bit_pos as usize))
                        {
                            inv ^= cell.kind == CellKind::Not;
                            bit = a;
                            depth += 1;
                            continue;
                        }
                        break;
                    }
                    CellKind::Mux => {
                        let sel = cell.input_bits("S").and_then(|v| v.first()).copied();
                        if let Some(pinned) =
                            sel.and_then(|s| eval_static_bit(nl, domain_map, s, 8))
                        {
                            let pin = if pinned { "B" } else { "A" };
                            if let Some(&branch) =
                                cell.input_bits(pin).and_then(|v| v.get(bit_pos as usize))
                            {
                                bit = branch;
                                depth += 1;
                                continue;
                            }
                        }
                        let a = cell
                            .input_bits("A")
                            .and_then(|v| v.get(bit_pos as usize))
                            .copied();
                        let b = cell
                            .input_bits("B")
                            .and_then(|v| v.get(bit_pos as usize))
                            .copied();
                        if let (Some(a), Some(b), Some(s)) = (a, b, sel) {
                            match (eval_const_bit(nl, a), eval_const_bit(nl, b)) {
                                (Some(false), Some(true)) => {
                                    bit = s;
                                    depth += 1;
                                    continue;
                                }
                                (Some(true), Some(false)) => {
                                    inv = !inv;
                                    bit = s;
                                    depth += 1;
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        return ResetTrace {
                            source_name: format!("comb:{}", cell.name),
                            is_sync_release: false,
                            comb_driven: true,
                            inverted: inv,
                        };
                    }
                    kind if kind.is_flop() => {
                        if let Some(chain) =
                            detect_reset_sync_chain(nl, domain_map, clock_tree, cell_id, bit)
                        {
                            if !chain.deassert_stuck {
                                return ResetTrace {
                                    source_name: format!(
                                        "{} (sync-release)",
                                        chain.raw_reset_source
                                    ),
                                    is_sync_release: true,
                                    comb_driven: false,
                                    inverted: inv,
                                };
                            }
                        }
                        return ResetTrace {
                            source_name: nl.flop_display_name(cell_id),
                            is_sync_release: false,
                            comb_driven: false,
                            inverted: inv,
                        };
                    }
                    _ => {
                        return ResetTrace {
                            source_name: format!("comb:{}", cell.name),
                            is_sync_release: false,
                            comb_driven: true,
                            inverted: inv,
                        };
                    }
                }
            }
        }
    }

    ResetTrace {
        source_name: nl.bit_label(bit),
        is_sync_release: false,
        comb_driven: true,
        inverted: inv,
    }
}

/// Evaluate a constant bit through buffers/inverters (`Some(false)` for `0`, `Some(true)` for `1`).
pub fn eval_const_bit(nl: &Netlist, mut bit: BitId) -> Option<bool> {
    let mut inv = false;
    for _ in 0..8 {
        if let Some(v) = bit.const_bool() {
            return Some(v ^ inv);
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            return None;
        };
        let cell = nl.cell(cell_id);
        match cell.kind {
            CellKind::Buf => bit = *cell.input_bits("A")?.get(bit_pos as usize)?,
            CellKind::Not => {
                inv = !inv;
                bit = *cell.input_bits("A")?.get(bit_pos as usize)?;
            }
            _ => return None,
        }
    }
    None
}

/// Peel buffers, inverters, static `set_case_analysis` muxes, and Yosys `$dffsr` polarity `$mux(1,0,s)`/`$mux(0,1,s)`,
/// returning `(root_bit, root_assert_high)`.
/// When `reject_masked_mux` is true (`$dffsr` CLR/SET), returns `None` on priority-masking `$mux(0,sub,m)`/`$mux(sub,0,m)`.
pub(crate) fn peel_ctrl_root(
    nl: &Netlist,
    dm: &DomainMap,
    mut bit: BitId,
    pin_active_high: bool,
    reject_masked_mux: bool,
) -> Option<(BitId, bool)> {
    let mut inv = false;
    let mut seen_mux = HashSet::new();
    for _ in 0..32 {
        let (peeled, sub_inv, incomplete) = trace_buf_not(nl, bit, DEFAULT_BUF_NOT_HOPS);
        if incomplete || peeled.is_const() {
            return None;
        }
        inv ^= sub_inv;
        bit = peeled;
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            return Some((bit, pin_active_high ^ inv));
        };
        let cell = nl.cell(cell_id);
        match cell.kind {
            CellKind::Mux => {
                if !seen_mux.insert(bit) {
                    return None;
                }
                let a = *cell.input_bits("A")?.get(bit_pos as usize)?;
                let b = *cell.input_bits("B")?.get(bit_pos as usize)?;
                let s = *cell.input_bits("S")?.first()?;
                if let Some(pinned) = eval_static_bit(nl, dm, s, 8) {
                    bit = if pinned { b } else { a };
                } else {
                    match (eval_const_bit(nl, a), eval_const_bit(nl, b)) {
                        (Some(false), Some(true)) => bit = s,
                        (Some(true), Some(false)) => {
                            inv = !inv;
                            bit = s;
                        }
                        (ca, cb)
                            if reject_masked_mux && (ca == Some(false) || cb == Some(false)) =>
                        {
                            return None;
                        }
                        _ => return Some((bit, pin_active_high ^ inv)),
                    }
                }
            }
            _ => return Some((bit, pin_active_high ^ inv)),
        }
    }
    None
}

/// Active unmasked asynchronous reset controls `(pin_name, raw_reset_bit, root_assert_high, assert_value)`
/// of a flop bit (`$adff`/`$aldff`/`$dffsr`).
pub fn async_reset_controls_of_flop_bit(
    nl: &Netlist,
    dm: &DomainMap,
    cell_id: CellId,
    pos: usize,
) -> Vec<(&'static str, BitId, bool, Option<bool>)> {
    let Some(ff) = nl.cell(cell_id).ff_info.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arst) = ff.async_rst_bit {
        if eval_static_bit(nl, dm, arst, 8) != Some(!ff.async_rst_active_high) {
            if let Some((root, assert_hi)) =
                peel_ctrl_root(nl, dm, arst, ff.async_rst_active_high, false)
            {
                let pin = if ff.is_aload { "ALOAD" } else { "ARST" };
                let aval = ff.arst_values.get(pos).copied().flatten();
                out.push((pin, root, assert_hi, aval));
            }
        }
    }
    if let Some(&clr) = ff.clr_bits.get(pos) {
        if eval_static_bit(nl, dm, clr, 8) != Some(!ff.clr_active_high) {
            if let Some((root, assert_hi)) = peel_ctrl_root(nl, dm, clr, ff.clr_active_high, true) {
                out.push(("CLR", root, assert_hi, Some(false)));
            }
        }
    }
    if let Some(&set) = ff.set_bits.get(pos) {
        if eval_static_bit(nl, dm, set, 8) != Some(!ff.set_active_high) {
            if let Some((root, assert_hi)) = peel_ctrl_root(nl, dm, set, ff.set_active_high, true) {
                out.push(("SET", root, assert_hi, Some(true)));
            }
        }
    }
    out
}

/// Primary asynchronous reset `(raw_reset_bit, root_assert_high, assert_value)` of a flop bit (`$adff`/`$aldff`/`$dffsr`).
pub fn primary_async_reset_of_flop_bit(
    nl: &Netlist,
    dm: &DomainMap,
    cell_id: CellId,
    pos: usize,
) -> Option<(BitId, bool, Option<bool>)> {
    async_reset_controls_of_flop_bit(nl, dm, cell_id, pos)
        .into_iter()
        .next()
        .map(|(_, root, assert_hi, aval)| (root, assert_hi, aval))
}

/// Detect an async-assert / sync-deassert reset synchronizer ending at `out_bit` of `tail_cell`:
/// at least two same-domain flop bits sharing one async reset root and effective assertion polarity,
/// shifting a constant (or the reset itself) from the head stage. Works per `(cell, bit)` so packed
/// `logic [1:0] sync_q` and `$dffsr` chains are recognised.
pub fn detect_reset_sync_chain(
    nl: &Netlist,
    domain_map: &DomainMap,
    clock_tree: &ClockTreeAnalysis,
    tail_cell: CellId,
    out_bit: BitId,
) -> Option<ResetSyncChain> {
    let tail_ff = nl.cell(tail_cell).ff_info.as_ref()?;
    let tail_pos = tail_ff.q_bits.iter().position(|&q| q == out_bit)?;
    let tail_dom = assigned_single_domain(clock_tree, tail_cell)?;
    for (tail_pin, common_arst, common_assert_hi, tail_assert_opt) in
        async_reset_controls_of_flop_bit(nl, domain_map, tail_cell, tail_pos)
    {
        let Some(tail_assert) = tail_assert_opt else {
            continue;
        };
        if let Some(chain) = trace_reset_sync_candidate(
            nl,
            domain_map,
            clock_tree,
            tail_cell,
            tail_pos,
            tail_dom,
            out_bit,
            tail_pin,
            common_arst,
            common_assert_hi,
            tail_assert,
        ) {
            return Some(chain);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn trace_reset_sync_candidate(
    nl: &Netlist,
    domain_map: &DomainMap,
    clock_tree: &ClockTreeAnalysis,
    tail_cell: CellId,
    tail_pos: usize,
    tail_dom: crate::setup::domain_map::DomainId,
    out_bit: BitId,
    tail_pin: &'static str,
    common_arst: BitId,
    common_assert_hi: bool,
    tail_assert: bool,
) -> Option<ResetSyncChain> {
    let mut stage_bits: Vec<(CellId, u32)> = vec![(tail_cell, tail_pos as u32)];
    let mut stage_pins: Vec<&'static str> = vec![tail_pin];
    let (mut cur_cell, mut cur_pos, mut cur_assert) = (tail_cell, tail_pos, tail_assert);
    let mut chain_inv = false;

    loop {
        let ff = nl.cell(cur_cell).ff_info.as_ref()?;
        if let Some(en) = ff.en_bit {
            if eval_const_bit(nl, en) != Some(ff.en_active_high) {
                return None;
            }
        }
        let raw_d = *ff.d_bits.get(cur_pos)?;
        let (d_bit, d_inv, incomplete) = trace_buf_not(nl, raw_d, DEFAULT_BUF_NOT_HOPS);
        if incomplete {
            return None;
        }
        let const_d = eval_const_bit(nl, raw_d);
        if const_d.is_some() || d_bit == common_arst {
            if stage_bits.len() >= 2 {
                let head_released = const_d.unwrap_or((!common_assert_hi) ^ d_inv);
                let deassert_stuck = (head_released ^ chain_inv) == tail_assert;
                stage_bits.reverse();
                stage_pins.reverse();
                let raw_name = domain_map
                    .declared_resets
                    .get(&common_arst)
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| nl.bit_label(common_arst));
                let mut stages: Vec<CellId> = Vec::new();
                for &(c, _) in &stage_bits {
                    if !stages.contains(&c) {
                        stages.push(c);
                    }
                }
                return Some(ResetSyncChain {
                    raw_reset_source: raw_name,
                    raw_reset_bit: common_arst,
                    stages,
                    stage_bits,
                    stage_pins,
                    output_bit: out_bit,
                    deassert_stuck,
                });
            }
            return None;
        }
        let BitDriver::CellOut {
            cell_id: prev_id,
            bit_pos: prev_pos,
            ..
        } = nl.driver_of(d_bit)?
        else {
            return None;
        };
        if !nl.cell(prev_id).kind.is_flop() || stage_bits.contains(&(prev_id, prev_pos)) {
            return None;
        }
        let prev_dom = assigned_single_domain(clock_tree, prev_id)?;
        if prev_dom != tail_dom {
            return None;
        }
        let (prev_pin, _, _, Some(prev_assert)) =
            async_reset_controls_of_flop_bit(nl, domain_map, prev_id, prev_pos as usize)
                .into_iter()
                .find(|&(_, arst, assert_hi, aval)| {
                    arst == common_arst
                        && assert_hi == common_assert_hi
                        && aval.is_some_and(|v| (v ^ d_inv) == cur_assert)
                })?
        else {
            return None;
        };
        chain_inv ^= d_inv;
        stage_bits.push((prev_id, prev_pos));
        stage_pins.push(prev_pin);
        cur_cell = prev_id;
        cur_pos = prev_pos as usize;
        cur_assert = prev_assert;
    }
}

fn assigned_single_domain(
    clock_tree: &ClockTreeAnalysis,
    cell_id: CellId,
) -> Option<crate::setup::domain_map::DomainId> {
    match clock_tree.flop_assignments.get(&cell_id)? {
        ClockAssignStatus::Assigned { domains, .. } if domains.len() == 1 => Some(domains[0]),
        _ => None,
    }
}

/// Trace back through single-bit buffers (`$buf`/`$pos`) and inverters (`$not`/1-bit `$logic_not`),
/// returning `(root_bit, inverted, incomplete)`.
/// `incomplete` is `true` when a combinational buffer/inverter cycle or `max_hops` limit stops the trace.
pub fn trace_buf_not(nl: &Netlist, mut bit: BitId, max_hops: usize) -> (BitId, bool, bool) {
    let mut inv = false;
    let mut seen = HashSet::new();
    for _ in 0..max_hops {
        if bit.is_const() {
            return (bit, inv, false);
        }
        if !seen.insert(bit) {
            return (bit, inv, true);
        }
        let Some(BitDriver::CellOut {
            cell_id, bit_pos, ..
        }) = nl.driver_of(bit)
        else {
            return (bit, inv, false);
        };
        let cell = nl.cell(cell_id);
        if matches!(cell.kind, CellKind::Buf | CellKind::Not) {
            if let Some(&a) = cell.input_bits("A").and_then(|v| v.get(bit_pos as usize)) {
                inv ^= cell.kind == CellKind::Not;
                bit = a;
                continue;
            }
        }
        return (bit, inv, false);
    }
    let stopped_mid_chain = !bit.is_const()
        && matches!(
            nl.driver_of(bit),
            Some(BitDriver::CellOut { cell_id, bit_pos, .. })
                if matches!(nl.cell(cell_id).kind, CellKind::Buf | CellKind::Not)
                    && nl
                        .cell(cell_id)
                        .input_bits("A")
                        .and_then(|v| v.get(bit_pos as usize))
                        .is_some()
        );
    (bit, inv, stopped_mid_chain)
}

pub fn peel_buf_not(nl: &Netlist, bit: BitId) -> BitId {
    trace_buf_not(nl, bit, DEFAULT_BUF_NOT_HOPS).0
}
